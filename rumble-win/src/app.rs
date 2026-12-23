//! The main window, which shows one of two screens depending on whether a session
//! is up.
//!
//! **Setup**, when idle: everything you configure — your name, room password,
//! listen port, audio devices and options, mic loopback test, saved servers,
//! and the recording hotkey — plus the two ways to start a session.
//!
//! **In call**, while connected or hosting: what the session settled on (devices
//! and address) as plain read-outs, who is present with per-peer volume/mute,
//! the microphone toggle, a live mic level meter, and a way out.
//!
//! Both screens live directly on the main window, arranged by two independent
//! two-level [`nwg::FlexboxLayout`] trees (root column → horizontal row
//! sub-layouts → controls). Keeping every control a direct child of `window`
//! avoids container `Frame` HWNDs so `WM_DRAWITEM` continues to reach the
//! window's raw handler for the owner-drawn microphone button.
//!
//! Everything that is not Win32 — the [`Session`] pipeline, [`MicTest`], the
//! device list, the settings and their config file — comes from `rumble-app`,
//! so this module is only the window: widgets, layout, and the Win32 facilities
//! the UI needs (`RegisterHotKey`, owner-draw painting, and min-size tracking).

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Receiver;
use std::sync::Arc;
use std::time::Duration;

use native_windows_derive as nwd;
use native_windows_gui as nwg;

use nwd::NwgUi;
use nwg::stretch::geometry::{Rect, Size};
use nwg::stretch::style::{AlignItems, AlignSelf, Dimension, FlexDirection};
use nwg::NativeUi;

use rumble_app::state::{AppState, Hotkey, Key, Server, DEFAULT_PORT};
use rumble_app::{config, devices, ConnectedLink, MicTest, Session, SessionOptions};
use rumble_proto::SessionEvent;

/// A cheaply-clonable handle to the settings shared between this window's
/// controls. The GUI is single-threaded, so `Rc<RefCell<_>>` is enough.
type Shared = Rc<RefCell<AppState>>;

/// Initial and minimum window dimensions (in logical pixels).
const INITIAL_WINDOW_SIZE: (i32, i32) = (500, 730);
const MIN_WINDOW_WIDTH: i32 = 460;
const MIN_WINDOW_HEIGHT: i32 = 680;

/// Width of the left form-label column on Setup, and on In-Call readouts.
const SETUP_LABEL_WIDTH: f32 = 108.0;
const CALL_LABEL_WIDTH: f32 = 76.0;
/// Standard height of single-line inputs, comboboxes, checkboxes, and buttons.
const ROW_HEIGHT: f32 = 28.0;
/// Height of section header labels.
const HEADER_HEIGHT: f32 = 20.0;
/// Height of primary bottom action buttons.
const ACTION_HEIGHT: f32 = 36.0;

/// Identifier for our single `RegisterHotKey` registration.
const HOTKEY_ID: i32 = 1;
/// `MOD_NOREPEAT` — suppress auto-repeat while the combo is held.
const MOD_NOREPEAT: u32 = 0x4000;

/// `MOD_ALT`, `MOD_CONTROL`, `MOD_SHIFT` and `MOD_WIN`, in the order
/// [`Hotkey`]'s flags are read below.
const MOD_ALT: u32 = 0x0001;
const MOD_CONTROL: u32 = 0x0002;
const MOD_SHIFT: u32 = 0x0004;
const MOD_WIN: u32 = 0x0008;

/// The modifier bitmask `RegisterHotKey` wants, without `MOD_NOREPEAT`.
///
/// [`Hotkey`] stores the combination as intent rather than as any platform's
/// encoding, so the mapping onto Win32 lives here with the call that needs it.
fn win32_modifiers(hotkey: &Hotkey) -> u32 {
    let mut m = 0;
    if hotkey.alt {
        m |= MOD_ALT;
    }
    if hotkey.ctrl {
        m |= MOD_CONTROL;
    }
    if hotkey.shift {
        m |= MOD_SHIFT;
    }
    if hotkey.meta {
        m |= MOD_WIN;
    }
    m
}

/// How often to poll the roster, talking state, and mic VU meters.
const REFRESH_INTERVAL: Duration = Duration::from_millis(120);

/// Prefix for a participant who is talking, and the blank that stands in for it
/// otherwise.
const TALKING_PREFIX: &str = "\u{1F50A} ";
const SILENT_PREFIX: &str = "     ";

/// Pending asynchronous connection result polled by `refresh_timer`.
struct PendingConnect {
    rx: Receiver<Result<ConnectedLink, String>>,
    input: Option<String>,
    output: Option<String>,
    options: SessionOptions,
}

#[derive(Default, NwgUi)]
pub struct RumbleApp {
    /// Servers, selection, name, host port, and hotkey. Persisted on every change.
    state: Shared,
    /// The active session, present while connected or hosting.
    session: RefCell<Option<Session>>,
    /// Active local mic-to-speaker loopback test while on Setup.
    mic_test: RefCell<Option<MicTest>>,
    /// Last rendered status text for `test_mic_status`, to skip redundant repaints.
    shown_test_status: RefCell<String>,
    /// Last rendered progress-bar position for the Setup mic test (`0..=100`).
    shown_test_level: RefCell<u32>,
    /// Last rendered progress-bar position for the In-Call mic meter (`0..=100`).
    shown_call_level: RefCell<u32>,
    /// Last rendered input/output labels on In-Call (updated if stream recovers).
    shown_call_input: RefCell<String>,
    shown_call_output: RefCell<String>,
    /// In-flight background TCP connect, keeping the Win32 message loop responsive.
    pending_connect: RefCell<Option<PendingConnect>>,
    /// The rows currently shown in the participant list, so the timer can skip
    /// the update when nothing has changed.
    shown_roster: RefCell<Vec<String>>,
    /// Session ids matching each row in `roster_list`, for local mute/volume.
    roster_ids: RefCell<Vec<(u32, bool)>>,
    /// Whether the microphone is currently transmitting. Shared between the
    /// button's click handler, the hotkey handler, the owner-draw painter, and the
    /// encoder thread.
    recording: Arc<AtomicBool>,
    /// Whether a session is currently active, so the global hotkey does not
    /// toggle `recording` while idle on the setup screen.
    in_call: Arc<AtomicBool>,

    // Created hidden so the first screen can be chosen before anything is shown.
    #[nwg_control(size: INITIAL_WINDOW_SIZE, position: (320, 100), title: "Rumble", flags: "MAIN_WINDOW")]
    #[nwg_events( OnWindowClose: [RumbleApp::on_close] )]
    window: nwg::Window,

    /// Polls the session for roster/talking changes and updates mic VU meters.
    #[nwg_control(parent: window, interval: REFRESH_INTERVAL, active: true)]
    #[nwg_events( OnTimerTick: [RumbleApp::on_refresh] )]
    refresh_timer: nwg::AnimationTimer,

    /// Semibold header font for section titles.
    #[nwg_resource(family: "Segoe UI", size: 15, weight: 600)]
    section_font: nwg::Font,

    /// Large semibold font for the microphone toggle button.
    #[nwg_resource(family: "Segoe UI", size: 20, weight: 600)]
    big_font: nwg::Font,

    // ==================== Setup screen ====================
    #[nwg_control(parent: window, text: "Session", font: Some(&data.section_font))]
    section_session: nwg::Label,

    #[nwg_control(parent: window, text: "Your name")]
    name_label: nwg::Label,

    #[nwg_control(parent: window, placeholder_text: Some("Shown to other participants"))]
    #[nwg_events( OnTextInput: [RumbleApp::apply_identity] )]
    name_input: nwg::TextInput,

    #[nwg_control(parent: window, text: "Room password")]
    password_label: nwg::Label,

    #[nwg_control(parent: window, placeholder_text: Some("Optional room password"))]
    password_input: nwg::TextInput,

    #[nwg_control(parent: window, text: "Host port")]
    listen_label: nwg::Label,

    #[nwg_control(parent: window)]
    #[nwg_events( OnTextInput: [RumbleApp::apply_identity] )]
    host_port_input: nwg::TextInput,

    #[nwg_control(parent: window, text: "Audio", font: Some(&data.section_font))]
    section_audio: nwg::Label,

    #[nwg_control(parent: window, text: "Input device")]
    input_label: nwg::Label,

    #[nwg_control(parent: window)]
    #[nwg_events( OnComboBoxClosed: [RumbleApp::on_device_selected] )]
    input_combo: nwg::ComboBox<String>,

    #[nwg_control(parent: window, text: "Output device")]
    output_label: nwg::Label,

    #[nwg_control(parent: window)]
    #[nwg_events( OnComboBoxClosed: [RumbleApp::on_device_selected] )]
    output_combo: nwg::ComboBox<String>,

    #[nwg_control(parent: window, text: "Noise suppression")]
    #[nwg_events( OnButtonClick: [RumbleApp::on_audio_option_changed] )]
    denoise_check: nwg::CheckBox,

    #[nwg_control(parent: window, text: "Voice-activity gate")]
    #[nwg_events( OnButtonClick: [RumbleApp::on_audio_option_changed] )]
    vad_check: nwg::CheckBox,

    #[nwg_control(parent: window, text: "Refresh")]
    #[nwg_events( OnButtonClick: [RumbleApp::on_refresh_devices] )]
    refresh_devices_button: nwg::Button,

    #[nwg_control(parent: window, text: "Test mic")]
    #[nwg_events( OnButtonClick: [RumbleApp::on_toggle_mic_test] )]
    test_mic_button: nwg::Button,

    #[nwg_control(parent: window, range: 0..100)]
    test_mic_bar: nwg::ProgressBar,

    #[nwg_control(parent: window, text: "", h_align: nwg::HTextAlign::Right)]
    test_mic_status: nwg::Label,

    #[nwg_control(parent: window, text: "Servers", font: Some(&data.section_font))]
    section_servers: nwg::Label,

    #[nwg_control(parent: window)]
    #[nwg_events( OnListBoxSelect: [RumbleApp::on_server_selected] )]
    server_list: nwg::ListBox<String>,

    #[nwg_control(parent: window, placeholder_text: Some("192.168.1.10 or host.local"))]
    new_host_input: nwg::TextInput,

    #[nwg_control(parent: window, placeholder_text: Some("Port"))]
    new_port_input: nwg::TextInput,

    #[nwg_control(parent: window, text: "Add")]
    #[nwg_events( OnButtonClick: [RumbleApp::on_add_server] )]
    add_button: nwg::Button,

    #[nwg_control(parent: window, text: "Remove")]
    #[nwg_events( OnButtonClick: [RumbleApp::on_remove_server] )]
    remove_button: nwg::Button,

    #[nwg_control(parent: window, text: "Recording hotkey", font: Some(&data.section_font))]
    section_hotkey: nwg::Label,

    #[nwg_control(parent: window, text: "Ctrl")]
    #[nwg_events( OnButtonClick: [RumbleApp::apply_hotkey] )]
    ctrl_check: nwg::CheckBox,

    #[nwg_control(parent: window, text: "Alt")]
    #[nwg_events( OnButtonClick: [RumbleApp::apply_hotkey] )]
    alt_check: nwg::CheckBox,

    #[nwg_control(parent: window, text: "Shift")]
    #[nwg_events( OnButtonClick: [RumbleApp::apply_hotkey] )]
    shift_check: nwg::CheckBox,

    #[nwg_control(parent: window, text: "Win")]
    #[nwg_events( OnButtonClick: [RumbleApp::apply_hotkey] )]
    win_check: nwg::CheckBox,

    #[nwg_control(parent: window, text: "Key", h_align: nwg::HTextAlign::Right)]
    key_label: nwg::Label,

    #[nwg_control(parent: window)]
    #[nwg_events( OnComboBoxClosed: [RumbleApp::apply_hotkey] )]
    key_combo: nwg::ComboBox<String>,

    #[nwg_control(parent: window, text: "Connect")]
    #[nwg_events( OnButtonClick: [RumbleApp::on_connect] )]
    connect_button: nwg::Button,

    #[nwg_control(parent: window, text: "Host a session")]
    #[nwg_events( OnButtonClick: [RumbleApp::on_host] )]
    host_button: nwg::Button,

    // ==================== In-call screen ====================
    #[nwg_control(parent: window, text: "Active session", font: Some(&data.section_font))]
    call_section_info: nwg::Label,

    #[nwg_control(parent: window, text: "Session")]
    call_session_label: nwg::Label,

    #[nwg_control(parent: window, text: "")]
    call_session_value: nwg::Label,

    #[nwg_control(parent: window, text: "Input")]
    call_input_label: nwg::Label,

    #[nwg_control(parent: window, text: "")]
    call_input_value: nwg::Label,

    #[nwg_control(parent: window, text: "Output")]
    call_output_label: nwg::Label,

    #[nwg_control(parent: window, text: "")]
    call_output_value: nwg::Label,

    #[nwg_control(parent: window, text: "Participants", font: Some(&data.section_font))]
    roster_caption: nwg::Label,

    #[nwg_control(parent: window)]
    roster_list: nwg::ListBox<String>,

    #[nwg_control(parent: window, text: "Vol -")]
    #[nwg_events( OnButtonClick: [RumbleApp::on_peer_vol_down] )]
    peer_vol_down_button: nwg::Button,

    #[nwg_control(parent: window, text: "Vol +")]
    #[nwg_events( OnButtonClick: [RumbleApp::on_peer_vol_up] )]
    peer_vol_up_button: nwg::Button,

    #[nwg_control(parent: window, text: "Mute / Unmute peer")]
    #[nwg_events( OnButtonClick: [RumbleApp::on_mute_selected_peer] )]
    mute_peer_button: nwg::Button,

    // Big microphone toggle. It is repainted red/green by an owner-draw handler
    // (see `setup_window_hooks`); the text here is only a pre-paint fallback.
    #[nwg_control(parent: window, text: "Start microphone", font: Some(&data.big_font))]
    #[nwg_events( OnButtonClick: [RumbleApp::toggle_mic] )]
    mic_button: nwg::Button,

    #[nwg_control(parent: window, text: "Mic level")]
    call_mic_label: nwg::Label,

    #[nwg_control(parent: window, range: 0..100)]
    call_mic_bar: nwg::ProgressBar,

    #[nwg_control(parent: window, text: "Recording hotkey: \u{2014}")]
    call_hint_label: nwg::Label,

    #[nwg_control(parent: window, text: "Deafen")]
    #[nwg_events( OnButtonClick: [RumbleApp::on_toggle_deafen] )]
    deafen_button: nwg::Button,

    #[nwg_control(parent: window, text: "Disconnect")]
    #[nwg_events( OnButtonClick: [RumbleApp::on_disconnect] )]
    disconnect_button: nwg::Button,
}

impl RumbleApp {
    // --- Screen switching --------------------------------------------------

    /// Show one screen's controls and hide the other's.
    fn show_screen(&self, in_call: bool) {
        let setup = [
            &self.section_session.handle,
            &self.name_label.handle,
            &self.name_input.handle,
            &self.password_label.handle,
            &self.password_input.handle,
            &self.listen_label.handle,
            &self.host_port_input.handle,
            &self.section_audio.handle,
            &self.input_label.handle,
            &self.input_combo.handle,
            &self.output_label.handle,
            &self.output_combo.handle,
            &self.denoise_check.handle,
            &self.vad_check.handle,
            &self.refresh_devices_button.handle,
            &self.test_mic_button.handle,
            &self.test_mic_bar.handle,
            &self.test_mic_status.handle,
            &self.section_servers.handle,
            &self.server_list.handle,
            &self.new_host_input.handle,
            &self.new_port_input.handle,
            &self.add_button.handle,
            &self.remove_button.handle,
            &self.section_hotkey.handle,
            &self.ctrl_check.handle,
            &self.alt_check.handle,
            &self.shift_check.handle,
            &self.win_check.handle,
            &self.key_label.handle,
            &self.key_combo.handle,
            &self.connect_button.handle,
            &self.host_button.handle,
        ];
        let call = [
            &self.call_section_info.handle,
            &self.call_session_label.handle,
            &self.call_session_value.handle,
            &self.call_input_label.handle,
            &self.call_input_value.handle,
            &self.call_output_label.handle,
            &self.call_output_value.handle,
            &self.roster_caption.handle,
            &self.roster_list.handle,
            &self.peer_vol_down_button.handle,
            &self.peer_vol_up_button.handle,
            &self.mute_peer_button.handle,
            &self.mic_button.handle,
            &self.call_mic_label.handle,
            &self.call_mic_bar.handle,
            &self.call_hint_label.handle,
            &self.deafen_button.handle,
            &self.disconnect_button.handle,
        ];

        for handle in setup {
            show(handle, !in_call);
        }
        for handle in call {
            show(handle, in_call);
        }
        if let Some(hwnd) = self.window.handle.hwnd() {
            // SAFETY: `hwnd` is the live main window owned by this UI.
            unsafe {
                winapi::um::winuser::InvalidateRect(hwnd, std::ptr::null(), 1);
            }
        }
    }

    fn on_close(&self) {
        // Leave the session (or mic test) before the window goes, so peers see
        // us depart rather than time out.
        self.mic_test.borrow_mut().take();
        self.session.borrow_mut().take();
        nwg::stop_thread_dispatch();
    }

    // --- Setup screen ------------------------------------------------------

    /// Read the name and listen port back into the shared state.
    fn apply_identity(&self) {
        {
            let mut state = self.state.borrow_mut();
            state.name = self.name_input.text();
            // Only accept a usable port. Mid-edit the field is briefly empty or
            // nonsense, and overwriting the stored value then would fight the
            // user's typing.
            if let Ok(port) = self.host_port_input.text().trim().parse::<u16>() {
                if port != 0 {
                    state.host_port = port;
                }
            }
        }
        self.persist();
    }

    fn on_server_selected(&self) {
        self.state.borrow_mut().selected = self.server_list.selection();
        self.persist();
        self.refresh_start_buttons();
    }

    fn on_add_server(&self) {
        let host = self.new_host_input.text();
        let host = host.trim();
        if host.is_empty() {
            nwg::modal_error_message(
                &self.window,
                "Invalid server",
                "Enter a host: an IP address or hostname.",
            );
            return;
        }
        let port: u16 = match self.new_port_input.text().trim().parse() {
            Ok(p) if p != 0 => p,
            _ => {
                nwg::modal_error_message(
                    &self.window,
                    "Invalid port",
                    "Port must be a whole number between 1 and 65535.",
                );
                return;
            }
        };

        {
            let mut state = self.state.borrow_mut();
            state.servers.push(Server {
                host: host.to_string(),
                port,
            });
            // Select the server that was just added.
            state.selected = Some(state.servers.len() - 1);
        }

        self.reload_server_list();
        self.new_host_input.set_text("");
        self.new_host_input.set_focus();
        self.persist();
        self.refresh_start_buttons();
    }

    fn on_remove_server(&self) {
        let Some(index) = self.server_list.selection() else {
            return;
        };
        {
            let mut state = self.state.borrow_mut();
            if index >= state.servers.len() {
                return;
            }
            state.servers.remove(index);
            state.selected = if state.servers.is_empty() {
                None
            } else {
                Some(index.min(state.servers.len() - 1))
            };
        }
        self.reload_server_list();
        self.persist();
        self.refresh_start_buttons();
    }

    /// Read the checkboxes and key selector into the shared hotkey, then apply it.
    fn apply_hotkey(&self) {
        let key = self
            .key_combo
            .selection()
            .and_then(|i| Key::choices().get(i).copied())
            .unwrap_or_default();

        self.state.borrow_mut().hotkey = Hotkey {
            ctrl: is_checked(&self.ctrl_check),
            alt: is_checked(&self.alt_check),
            shift: is_checked(&self.shift_check),
            meta: is_checked(&self.win_check),
            key,
        };
        self.persist();
        self.reapply_hotkey();
    }

    /// Rebuild the server list from the shared state and reflect the selection.
    fn reload_server_list(&self) {
        let (items, selected) = {
            let state = self.state.borrow();
            (
                state
                    .servers
                    .iter()
                    .map(Server::display)
                    .collect::<Vec<_>>(),
                state.selected,
            )
        };
        self.server_list.set_collection(items);
        self.server_list.set_selection(selected);
    }

    fn on_device_selected(&self) {
        let (input, output) = self.selected_devices();
        {
            let mut state = self.state.borrow_mut();
            state.input_device = input;
            state.output_device = output;
        }
        self.persist();
        self.restart_mic_test_if_active();
    }

    fn on_refresh_devices(&self) {
        self.stop_mic_test();
        let (pref_in, pref_out) = {
            let state = self.state.borrow();
            (state.input_device.clone(), state.output_device.clone())
        };
        let inputs = devices::input_device_names();
        let in_sel = pref_in
            .as_deref()
            .and_then(|name| inputs.iter().position(|n| n == name))
            .or_else(|| devices::default_input_row(&inputs));
        self.input_combo.set_collection(inputs);
        self.input_combo.set_selection(in_sel);

        let outputs = devices::output_device_names();
        let out_sel = pref_out
            .as_deref()
            .and_then(|name| outputs.iter().position(|n| n == name))
            .or_else(|| devices::default_output_row(&outputs));
        self.output_combo.set_collection(outputs);
        self.output_combo.set_selection(out_sel);
    }

    fn on_audio_option_changed(&self) {
        {
            let mut state = self.state.borrow_mut();
            state.denoise = is_checked(&self.denoise_check);
            state.vad_enabled = is_checked(&self.vad_check);
        }
        self.persist();
        self.restart_mic_test_if_active();
    }

    fn on_toggle_mic_test(&self) {
        if self.mic_test.borrow().is_some() {
            self.stop_mic_test();
            return;
        }
        self.start_mic_test();
    }

    fn start_mic_test(&self) {
        if self.pending_connect.borrow().is_some() || self.session.borrow().is_some() {
            return;
        }
        self.stop_mic_test();
        let (input, output) = self.selected_devices();
        let options = self.state.borrow().session_options(None);
        match MicTest::start(input.as_deref(), output.as_deref(), options) {
            Ok(test) => {
                *self.mic_test.borrow_mut() = Some(test);
                self.test_mic_button.set_text("Stop mic test");
                self.set_test_status("Listening".to_string());
                self.set_test_level(0);
            }
            Err(e) => {
                nwg::modal_error_message(&self.window, "Mic test failed", &format!("{e:#}"));
            }
        }
    }

    fn stop_mic_test(&self) {
        let had = self.mic_test.borrow_mut().take().is_some();
        if had {
            self.test_mic_button.set_text("Test mic");
            self.set_test_status(String::new());
            self.set_test_level(0);
        }
    }

    fn restart_mic_test_if_active(&self) {
        if self.mic_test.borrow().is_some() {
            self.start_mic_test();
        }
    }

    fn set_test_status(&self, text: String) {
        if *self.shown_test_status.borrow() == text {
            return;
        }
        self.test_mic_status.set_text(&text);
        *self.shown_test_status.borrow_mut() = text;
    }

    fn set_test_level(&self, level: u32) {
        let clamped = level.min(100);
        if *self.shown_test_level.borrow() == clamped {
            return;
        }
        self.test_mic_bar.set_pos(clamped);
        *self.shown_test_level.borrow_mut() = clamped;
    }

    fn set_call_level(&self, level: u32) {
        let clamped = level.min(100);
        if *self.shown_call_level.borrow() == clamped {
            return;
        }
        self.call_mic_bar.set_pos(clamped);
        *self.shown_call_level.borrow_mut() = clamped;
    }

    fn refresh_mic_test(&self) {
        let state = {
            let slot = self.mic_test.borrow();
            let Some(test) = slot.as_ref() else {
                return;
            };
            (test.is_live(), test.is_talking(), test.mic_level())
        };
        let (live, talking, level) = state;
        if !live {
            self.stop_mic_test();
            nwg::modal_error_message(
                &self.window,
                "Mic test stopped",
                "The microphone test stopped unexpectedly.",
            );
            return;
        }
        let pct = ((level * 300.0).min(100.0)).round() as u32;
        self.set_test_level(pct);
        let status = if talking {
            "\u{1F50A} Live"
        } else {
            "\u{1F3A4} Ready"
        };
        self.set_test_status(status.to_string());
    }

    /// Reflect the stored name, port, audio options, and hotkey in their controls.
    fn reload_setup_controls(&self) {
        // Copy the values out and release the borrow first: `set_text` makes an
        // edit control notify synchronously, which re-enters `apply_identity` and
        // would panic taking a mutable borrow while this one is still live.
        let (name, host_port, hotkey, denoise, vad_enabled) = {
            let state = self.state.borrow();
            (
                state.name.clone(),
                state.host_port,
                state.hotkey,
                state.denoise,
                state.vad_enabled,
            )
        };
        self.name_input.set_text(&name);
        self.host_port_input.set_text(&host_port.to_string());
        self.new_port_input.set_text(&DEFAULT_PORT.to_string());
        self.denoise_check.set_check_state(checkbox_state(denoise));
        self.vad_check.set_check_state(checkbox_state(vad_enabled));

        self.ctrl_check.set_check_state(checkbox_state(hotkey.ctrl));
        self.alt_check.set_check_state(checkbox_state(hotkey.alt));
        self.shift_check
            .set_check_state(checkbox_state(hotkey.shift));
        self.win_check.set_check_state(checkbox_state(hotkey.meta));

        let choices = Key::choices();
        let names: Vec<String> = choices.iter().map(Key::name).collect();
        let selected = choices.iter().position(|key| *key == hotkey.key);
        self.key_combo.set_collection(names);
        self.key_combo.set_selection(selected);
    }

    /// Connect is only available once a server is selected and no connect is in flight.
    fn refresh_start_buttons(&self) {
        let busy = self.pending_connect.borrow().is_some();
        let has_server = self.state.borrow().selected_server().is_some();
        self.connect_button.set_enabled(has_server && !busy);
        self.connect_button
            .set_text(if busy { "Connecting..." } else { "Connect" });
        self.host_button.set_enabled(!busy);
        self.test_mic_button.set_enabled(!busy);
        self.remove_button.set_enabled(has_server && !busy);
    }

    fn persist(&self) {
        config::save(&self.state.borrow());
    }

    // --- Starting and ending a session -------------------------------------

    /// The device selections, read directly from the comboboxes so hot-plugging
    /// a device cannot shift indices against a fresh enumeration.
    fn selected_devices(&self) -> (Option<String>, Option<String>) {
        (
            self.input_combo.selection_string(),
            self.output_combo.selection_string(),
        )
    }

    fn current_password(&self) -> Option<String> {
        let pw = self.password_input.text();
        if pw.is_empty() {
            None
        } else {
            Some(pw)
        }
    }

    fn on_connect(&self) {
        if self.pending_connect.borrow().is_some() || self.session.borrow().is_some() {
            return;
        }
        self.stop_mic_test();
        let (addr, name, options) = {
            let state = self.state.borrow();
            match state.selected_server() {
                Some(server) => (
                    server.label(),
                    state.display_name(),
                    state.session_options(self.current_password()),
                ),
                None => {
                    drop(state);
                    nwg::modal_error_message(
                        &self.window,
                        "No server",
                        "Add and select a server to connect to, or host a session here.",
                    );
                    return;
                }
            }
        };

        let (input, output) = self.selected_devices();
        let password = options.password.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let res = ConnectedLink::connect(&addr, &name, password).map_err(|e| format!("{e:#}"));
            let _ = tx.send(res);
        });
        *self.pending_connect.borrow_mut() = Some(PendingConnect {
            rx,
            input,
            output,
            options,
        });
        self.refresh_start_buttons();
    }

    fn on_host(&self) {
        if self.pending_connect.borrow().is_some() || self.session.borrow().is_some() {
            return;
        }
        self.stop_mic_test();
        let port: u16 = match self.host_port_input.text().trim().parse() {
            Ok(p) if p != 0 => p,
            _ => {
                nwg::modal_error_message(
                    &self.window,
                    "Invalid port",
                    "Host port must be a whole number between 1 and 65535.",
                );
                return;
            }
        };
        let (name, options) = {
            let mut state = self.state.borrow_mut();
            state.host_port = port;
            let name = state.display_name();
            let options = state.session_options(self.current_password());
            (name, options)
        };
        self.persist();

        let (input, output) = self.selected_devices();
        match Session::host_with_options(
            input.as_deref(),
            output.as_deref(),
            port,
            &name,
            self.recording.clone(),
            options,
        ) {
            Ok(session) => self.begin_session(session, true),
            Err(e) => {
                nwg::modal_error_message(&self.window, "Could not host", &format!("{e:#}"));
            }
        }
    }

    fn on_toggle_deafen(&self) {
        let session = self.session.borrow();
        let Some(session) = session.as_ref() else {
            return;
        };
        let next = !session.mixer().is_deafened();
        session.mixer().set_deafened(next);
        self.deafen_button
            .set_text(if next { "Undeafen" } else { "Deafen" });
    }

    fn selected_remote_peer(&self) -> Option<u32> {
        let row = self.roster_list.selection()?;
        let &(id, is_you) = self.roster_ids.borrow().get(row)?;
        if is_you {
            None
        } else {
            Some(id)
        }
    }

    fn on_mute_selected_peer(&self) {
        let Some(id) = self.selected_remote_peer() else {
            return;
        };
        if let Some(session) = self.session.borrow().as_ref() {
            let muted = session.mixer().is_source_muted(id);
            session.mixer().set_source_muted(id, !muted);
        }
        self.refresh_roster();
    }

    fn adjust_selected_peer_gain(&self, delta: f32) {
        let Some(id) = self.selected_remote_peer() else {
            return;
        };
        if let Some(session) = self.session.borrow().as_ref() {
            let next = ((session.mixer().source_gain(id) + delta) * 4.0).round() / 4.0;
            session.mixer().set_source_gain(id, next);
        }
        self.refresh_roster();
    }

    fn on_peer_vol_down(&self) {
        self.adjust_selected_peer_gain(-0.25);
    }

    fn on_peer_vol_up(&self) {
        self.adjust_selected_peer_gain(0.25);
    }

    fn on_disconnect(&self) {
        self.end_session(None);
    }

    /// Adopt a freshly started session and switch to the in-call screen.
    fn begin_session(&self, session: Session, hosting: bool) {
        self.recording.store(false, Ordering::Relaxed);
        self.in_call.store(true, Ordering::Relaxed);
        let input_label = session.input_label();
        let output_label = session.output_label();
        self.call_session_value.set_text(session.label());
        self.call_input_value.set_text(&input_label);
        self.call_output_value.set_text(&output_label);
        *self.shown_call_input.borrow_mut() = input_label;
        *self.shown_call_output.borrow_mut() = output_label;
        self.set_call_level(0);
        self.deafen_button.set_text("Deafen");
        self.disconnect_button.set_text(if hosting {
            "Stop hosting"
        } else {
            "Disconnect"
        });

        *self.session.borrow_mut() = Some(session);
        self.show_screen(true);
        self.refresh_roster();
    }

    /// Drop the session and return to the setup screen, optionally explaining why.
    fn end_session(&self, reason: Option<String>) {
        self.in_call.store(false, Ordering::Relaxed);
        // Dropping stops the encoder thread and leaves (or shuts down) the
        // session; do it outside the borrow so nothing re-enters it.
        let session = self.session.borrow_mut().take();
        drop(session);

        // Stop transmitting, so the next session does not come up already live.
        self.recording.store(false, Ordering::Relaxed);

        self.shown_roster.borrow_mut().clear();
        self.roster_ids.borrow_mut().clear();
        self.roster_list.set_collection(Vec::new());
        self.set_call_level(0);
        self.show_screen(false);
        self.refresh_start_buttons();

        if let Some(reason) = reason {
            nwg::modal_info_message(&self.window, "Session ended", &reason);
        }
    }

    // --- In-call screen ----------------------------------------------------

    fn toggle_mic(&self) {
        if let Some(hwnd) = self.mic_button.handle.hwnd() {
            toggle_recording(&self.recording, hwnd);
        }
    }

    /// Poll pending async connects, mic test meters, and live session changes.
    fn on_refresh(&self) {
        // Check if an off-thread TCP connect completed.
        let finished_connect = {
            let mut slot = self.pending_connect.borrow_mut();
            match slot.as_ref().map(|p| p.rx.try_recv()) {
                Some(Ok(result)) => {
                    let pending = slot.take().unwrap();
                    Some((result, pending.input, pending.output, pending.options))
                }
                Some(Err(std::sync::mpsc::TryRecvError::Disconnected)) => {
                    slot.take();
                    Some((
                        Err("connection task aborted".to_string()),
                        None,
                        None,
                        SessionOptions::default(),
                    ))
                }
                _ => None,
            }
        };
        if let Some((result, input, output, options)) = finished_connect {
            self.refresh_start_buttons();
            match result.and_then(|link| {
                Session::attach_connected(
                    link,
                    input.as_deref(),
                    output.as_deref(),
                    self.recording.clone(),
                    options,
                )
                .map_err(|e| format!("{e:#}"))
            }) {
                Ok(session) => self.begin_session(session, false),
                Err(msg) => {
                    nwg::modal_error_message(&self.window, "Connection failed", &msg);
                }
            }
            return;
        }

        // Work out what needs doing without holding the borrow, since ending the
        // session takes a mutable one.
        let (ended, mic_pct, input_label, output_label) = {
            let session = self.session.borrow();
            let Some(session) = session.as_ref() else {
                drop(session);
                self.refresh_mic_test();
                return;
            };
            let reported = session
                .drain_events()
                .into_iter()
                .find_map(|event| match event {
                    SessionEvent::Disconnected { reason } => Some(reason),
                    _ => None,
                });
            let ended = match reported {
                Some(reason) => Some(reason),
                // A link that died without saying so — the host stopping, say.
                None if !session.is_live() => {
                    Some("the session is no longer available".to_string())
                }
                None => None,
            };
            let pct = ((session.mic_level() * 300.0).min(100.0)).round() as u32;
            (ended, pct, session.input_label(), session.output_label())
        };

        if let Some(reason) = ended {
            self.end_session(Some(reason));
            return;
        }
        self.set_call_level(mic_pct);
        if *self.shown_call_input.borrow() != input_label {
            self.call_input_value.set_text(&input_label);
            *self.shown_call_input.borrow_mut() = input_label;
        }
        if *self.shown_call_output.borrow() != output_label {
            self.call_output_value.set_text(&output_label);
            *self.shown_call_output.borrow_mut() = output_label;
        }
        self.refresh_roster();
    }

    /// Repaint the participant list, marking whoever is talking. Skipped when the
    /// rendered rows are unchanged, so the list box is left alone most ticks.
    fn refresh_roster(&self) {
        let (rows, ids): (Vec<String>, Vec<(u32, bool)>) = {
            let session = self.session.borrow();
            let Some(session) = session.as_ref() else {
                return;
            };
            let entries = session.roster();
            let mut counts: HashMap<&str, usize> = HashMap::new();
            for e in &entries {
                *counts.entry(e.name.as_str()).or_insert(0) += 1;
            }
            let mut rows = Vec::with_capacity(entries.len());
            let mut ids = Vec::with_capacity(entries.len());
            for entry in &entries {
                let prefix = if entry.talking {
                    TALKING_PREFIX
                } else {
                    SILENT_PREFIX
                };
                let disambig = if counts.get(entry.name.as_str()).copied().unwrap_or(0) > 1 {
                    format!(" (#{})", entry.id)
                } else {
                    String::new()
                };
                let gain_pct = (entry.gain * 100.0).round() as u32;
                let suffix = if entry.is_you {
                    "  (you)".to_string()
                } else if entry.muted {
                    "  [muted]".to_string()
                } else if gain_pct != 100 {
                    format!("  [{gain_pct}%]")
                } else {
                    String::new()
                };
                rows.push(format!("{prefix}{}{disambig}{suffix}", entry.name));
                ids.push((entry.id, entry.is_you));
            }
            (rows, ids)
        };

        *self.roster_ids.borrow_mut() = ids;
        if *self.shown_roster.borrow() == rows {
            return;
        }
        let prev_sel = self.roster_list.selection();
        self.roster_list.set_collection(rows.clone());
        if let Some(sel) = prev_sel.filter(|&i| i < rows.len()) {
            self.roster_list.set_selection(Some(sel));
        }
        *self.shown_roster.borrow_mut() = rows;
    }

    // --- Hotkey ------------------------------------------------------------

    /// (Re-)register the global recording hotkey from the shared state and show it
    /// on the in-call screen. A hotkey with no modifier is left unregistered.
    fn reapply_hotkey(&self) {
        let Some(hwnd) = self.window.handle.hwnd() else {
            return;
        };
        let hotkey = self.state.borrow().hotkey;

        // SAFETY: `hwnd` is a live window handle owned by this UI.
        let registered = unsafe {
            winapi::um::winuser::UnregisterHotKey(hwnd, HOTKEY_ID);
            if hotkey.has_modifier() {
                winapi::um::winuser::RegisterHotKey(
                    hwnd,
                    HOTKEY_ID,
                    win32_modifiers(&hotkey) | MOD_NOREPEAT,
                    hotkey.key.vk(),
                ) != 0
            } else {
                false
            }
        };

        let text = if !hotkey.has_modifier() {
            "Recording hotkey: none (choose a modifier)".to_string()
        } else if registered {
            format!("Recording hotkey: {}", hotkey.label())
        } else {
            format!(
                "Recording hotkey {} unavailable (in use by another app)",
                hotkey.label()
            )
        };
        self.call_hint_label.set_text(&text);
    }
}

// ---------------------------------------------------------------------------
// Flexbox layouts (kept strictly two-level: root column -> row -> controls)
// ---------------------------------------------------------------------------

fn pts(v: f32) -> Dimension {
    Dimension::Points(v)
}

fn rect_pts(start: f32, end: f32, top: f32, bottom: f32) -> Rect<Dimension> {
    Rect {
        start: pts(start),
        end: pts(end),
        top: pts(top),
        bottom: pts(bottom),
    }
}

fn row_margin(top: f32) -> Rect<Dimension> {
    rect_pts(0.0, 0.0, top, 0.0)
}

fn build_row(
    window: &nwg::Window,
    configure: impl FnOnce(nwg::FlexboxLayoutBuilder) -> nwg::FlexboxLayoutBuilder,
) -> Result<nwg::FlexboxLayout, nwg::NwgError> {
    let layout = nwg::FlexboxLayout::default();
    let builder = nwg::FlexboxLayout::builder()
        .parent(window)
        .flex_direction(FlexDirection::Row)
        .align_items(AlignItems::Center)
        .auto_size(false)
        .auto_spacing(None);
    configure(builder).build_partial(&layout)?;
    Ok(layout)
}

fn build_layouts(
    app: &RumbleApp,
) -> Result<(nwg::FlexboxLayout, nwg::FlexboxLayout), nwg::NwgError> {
    let w = &app.window;
    let gap = 8.0;
    let row_gap = 6.0;
    let section_gap = 12.0;

    // --- Setup screen rows ---
    let name_row = build_row(w, |b| {
        b.child(&app.name_label)
            .child_size(Size {
                width: pts(SETUP_LABEL_WIDTH),
                height: pts(ROW_HEIGHT),
            })
            .child(&app.name_input)
            .child_size(Size {
                width: Dimension::Auto,
                height: pts(ROW_HEIGHT),
            })
            .child_flex_grow(1.0)
            .child_margin(rect_pts(gap, 0.0, 0.0, 0.0))
    })?;

    let password_row = build_row(w, |b| {
        b.child(&app.password_label)
            .child_size(Size {
                width: pts(SETUP_LABEL_WIDTH),
                height: pts(ROW_HEIGHT),
            })
            .child(&app.password_input)
            .child_size(Size {
                width: Dimension::Auto,
                height: pts(ROW_HEIGHT),
            })
            .child_flex_grow(1.0)
            .child_margin(rect_pts(gap, 0.0, 0.0, 0.0))
    })?;

    let port_row = build_row(w, |b| {
        b.child(&app.listen_label)
            .child_size(Size {
                width: pts(SETUP_LABEL_WIDTH),
                height: pts(ROW_HEIGHT),
            })
            .child(&app.host_port_input)
            .child_size(Size {
                width: pts(96.0),
                height: pts(ROW_HEIGHT),
            })
            .child_margin(rect_pts(gap, 0.0, 0.0, 0.0))
    })?;

    let input_row = build_row(w, |b| {
        b.child(&app.input_label)
            .child_size(Size {
                width: pts(SETUP_LABEL_WIDTH),
                height: pts(ROW_HEIGHT),
            })
            .child(&app.input_combo)
            .child_size(Size {
                width: Dimension::Auto,
                height: pts(ROW_HEIGHT),
            })
            .child_flex_grow(1.0)
            .child_margin(rect_pts(gap, 0.0, 0.0, 0.0))
    })?;

    let output_row = build_row(w, |b| {
        b.child(&app.output_label)
            .child_size(Size {
                width: pts(SETUP_LABEL_WIDTH),
                height: pts(ROW_HEIGHT),
            })
            .child(&app.output_combo)
            .child_size(Size {
                width: Dimension::Auto,
                height: pts(ROW_HEIGHT),
            })
            .child_flex_grow(1.0)
            .child_margin(rect_pts(gap, 0.0, 0.0, 0.0))
    })?;

    let audio_opts_row = build_row(w, |b| {
        b.child(&app.denoise_check)
            .child_size(Size {
                width: pts(148.0),
                height: pts(ROW_HEIGHT),
            })
            .child(&app.vad_check)
            .child_size(Size {
                width: pts(152.0),
                height: pts(ROW_HEIGHT),
            })
            .child_margin(rect_pts(gap, 0.0, 0.0, 0.0))
            .child(&app.refresh_devices_button)
            .child_size(Size {
                width: Dimension::Auto,
                height: pts(ROW_HEIGHT),
            })
            .child_min_size(Size {
                width: pts(76.0),
                height: pts(ROW_HEIGHT),
            })
            .child_flex_grow(1.0)
            .child_margin(rect_pts(gap, 0.0, 0.0, 0.0))
    })?;

    let mic_test_row = build_row(w, |b| {
        b.child(&app.test_mic_button)
            .child_size(Size {
                width: pts(112.0),
                height: pts(ROW_HEIGHT),
            })
            .child(&app.test_mic_bar)
            .child_size(Size {
                width: Dimension::Auto,
                height: pts(16.0),
            })
            .child_flex_grow(1.0)
            .child_align_self(AlignSelf::Center)
            .child_margin(rect_pts(gap, 0.0, 0.0, 0.0))
            .child(&app.test_mic_status)
            .child_size(Size {
                width: pts(84.0),
                height: pts(ROW_HEIGHT),
            })
            .child_margin(rect_pts(gap, 0.0, 0.0, 0.0))
    })?;

    let add_server_row = build_row(w, |b| {
        b.child(&app.new_host_input)
            .child_size(Size {
                width: Dimension::Auto,
                height: pts(ROW_HEIGHT),
            })
            .child_flex_grow(1.0)
            .child(&app.new_port_input)
            .child_size(Size {
                width: pts(70.0),
                height: pts(ROW_HEIGHT),
            })
            .child_margin(rect_pts(6.0, 0.0, 0.0, 0.0))
            .child(&app.add_button)
            .child_size(Size {
                width: pts(64.0),
                height: pts(ROW_HEIGHT),
            })
            .child_margin(rect_pts(6.0, 0.0, 0.0, 0.0))
            .child(&app.remove_button)
            .child_size(Size {
                width: pts(74.0),
                height: pts(ROW_HEIGHT),
            })
            .child_margin(rect_pts(6.0, 0.0, 0.0, 0.0))
    })?;

    let hotkey_row = build_row(w, |b| {
        b.child(&app.ctrl_check)
            .child_size(Size {
                width: pts(54.0),
                height: pts(ROW_HEIGHT),
            })
            .child(&app.alt_check)
            .child_size(Size {
                width: pts(50.0),
                height: pts(ROW_HEIGHT),
            })
            .child_margin(rect_pts(4.0, 0.0, 0.0, 0.0))
            .child(&app.shift_check)
            .child_size(Size {
                width: pts(58.0),
                height: pts(ROW_HEIGHT),
            })
            .child_margin(rect_pts(4.0, 0.0, 0.0, 0.0))
            .child(&app.win_check)
            .child_size(Size {
                width: pts(54.0),
                height: pts(ROW_HEIGHT),
            })
            .child_margin(rect_pts(4.0, 0.0, 0.0, 0.0))
            .child(&app.key_label)
            .child_size(Size {
                width: pts(36.0),
                height: pts(ROW_HEIGHT),
            })
            .child_margin(rect_pts(4.0, 0.0, 0.0, 0.0))
            .child(&app.key_combo)
            .child_size(Size {
                width: Dimension::Auto,
                height: pts(ROW_HEIGHT),
            })
            .child_min_size(Size {
                width: pts(72.0),
                height: pts(ROW_HEIGHT),
            })
            .child_flex_grow(1.0)
            .child_margin(rect_pts(6.0, 0.0, 0.0, 0.0))
    })?;

    let setup_actions_row = build_row(w, |b| {
        b.child(&app.connect_button)
            .child_size(Size {
                width: Dimension::Auto,
                height: pts(ACTION_HEIGHT),
            })
            .child_flex_grow(1.0)
            .child(&app.host_button)
            .child_size(Size {
                width: Dimension::Auto,
                height: pts(ACTION_HEIGHT),
            })
            .child_flex_grow(1.0)
            .child_margin(rect_pts(gap, 0.0, 0.0, 0.0))
    })?;

    let setup_layout = nwg::FlexboxLayout::default();
    nwg::FlexboxLayout::builder()
        .parent(w)
        .flex_direction(FlexDirection::Column)
        .align_items(AlignItems::Stretch)
        .auto_size(false)
        .auto_spacing(None)
        .padding(rect_pts(16.0, 16.0, 14.0, 14.0))
        .child(&app.section_session)
        .child_size(Size {
            width: Dimension::Auto,
            height: pts(HEADER_HEIGHT),
        })
        .child_layout(&name_row)
        .child_size(Size {
            width: Dimension::Auto,
            height: pts(ROW_HEIGHT),
        })
        .child_margin(row_margin(row_gap))
        .child_layout(&password_row)
        .child_size(Size {
            width: Dimension::Auto,
            height: pts(ROW_HEIGHT),
        })
        .child_margin(row_margin(row_gap))
        .child_layout(&port_row)
        .child_size(Size {
            width: Dimension::Auto,
            height: pts(ROW_HEIGHT),
        })
        .child_margin(row_margin(row_gap))
        .child(&app.section_audio)
        .child_size(Size {
            width: Dimension::Auto,
            height: pts(HEADER_HEIGHT),
        })
        .child_margin(row_margin(section_gap))
        .child_layout(&input_row)
        .child_size(Size {
            width: Dimension::Auto,
            height: pts(ROW_HEIGHT),
        })
        .child_margin(row_margin(row_gap))
        .child_layout(&output_row)
        .child_size(Size {
            width: Dimension::Auto,
            height: pts(ROW_HEIGHT),
        })
        .child_margin(row_margin(row_gap))
        .child_layout(&audio_opts_row)
        .child_size(Size {
            width: Dimension::Auto,
            height: pts(ROW_HEIGHT),
        })
        .child_margin(row_margin(row_gap))
        .child_layout(&mic_test_row)
        .child_size(Size {
            width: Dimension::Auto,
            height: pts(ROW_HEIGHT),
        })
        .child_margin(row_margin(row_gap))
        .child(&app.section_servers)
        .child_size(Size {
            width: Dimension::Auto,
            height: pts(HEADER_HEIGHT),
        })
        .child_margin(row_margin(section_gap))
        .child(&app.server_list)
        .child_size(Size {
            width: Dimension::Auto,
            height: Dimension::Auto,
        })
        .child_min_size(Size {
            width: Dimension::Auto,
            height: pts(96.0),
        })
        .child_flex_grow(1.0)
        .child_margin(row_margin(row_gap))
        .child_layout(&add_server_row)
        .child_size(Size {
            width: Dimension::Auto,
            height: pts(ROW_HEIGHT),
        })
        .child_margin(row_margin(row_gap))
        .child(&app.section_hotkey)
        .child_size(Size {
            width: Dimension::Auto,
            height: pts(HEADER_HEIGHT),
        })
        .child_margin(row_margin(section_gap))
        .child_layout(&hotkey_row)
        .child_size(Size {
            width: Dimension::Auto,
            height: pts(ROW_HEIGHT),
        })
        .child_margin(row_margin(row_gap))
        .child_layout(&setup_actions_row)
        .child_size(Size {
            width: Dimension::Auto,
            height: pts(ACTION_HEIGHT),
        })
        .child_margin(row_margin(section_gap))
        .build(&setup_layout)?;

    // --- In-call screen rows ---
    let info_row_height = 24.0;
    let call_session_row = build_row(w, |b| {
        b.child(&app.call_session_label)
            .child_size(Size {
                width: pts(CALL_LABEL_WIDTH),
                height: pts(info_row_height),
            })
            .child(&app.call_session_value)
            .child_size(Size {
                width: Dimension::Auto,
                height: pts(info_row_height),
            })
            .child_flex_grow(1.0)
            .child_margin(rect_pts(gap, 0.0, 0.0, 0.0))
    })?;

    let call_input_row = build_row(w, |b| {
        b.child(&app.call_input_label)
            .child_size(Size {
                width: pts(CALL_LABEL_WIDTH),
                height: pts(info_row_height),
            })
            .child(&app.call_input_value)
            .child_size(Size {
                width: Dimension::Auto,
                height: pts(info_row_height),
            })
            .child_flex_grow(1.0)
            .child_margin(rect_pts(gap, 0.0, 0.0, 0.0))
    })?;

    let call_output_row = build_row(w, |b| {
        b.child(&app.call_output_label)
            .child_size(Size {
                width: pts(CALL_LABEL_WIDTH),
                height: pts(info_row_height),
            })
            .child(&app.call_output_value)
            .child_size(Size {
                width: Dimension::Auto,
                height: pts(info_row_height),
            })
            .child_flex_grow(1.0)
            .child_margin(rect_pts(gap, 0.0, 0.0, 0.0))
    })?;

    let peer_controls_row = build_row(w, |b| {
        b.child(&app.peer_vol_down_button)
            .child_size(Size {
                width: pts(76.0),
                height: pts(ROW_HEIGHT),
            })
            .child(&app.peer_vol_up_button)
            .child_size(Size {
                width: pts(76.0),
                height: pts(ROW_HEIGHT),
            })
            .child_margin(rect_pts(gap, 0.0, 0.0, 0.0))
            .child(&app.mute_peer_button)
            .child_size(Size {
                width: Dimension::Auto,
                height: pts(ROW_HEIGHT),
            })
            .child_flex_grow(1.0)
            .child_margin(rect_pts(gap, 0.0, 0.0, 0.0))
    })?;

    let call_mic_row = build_row(w, |b| {
        b.child(&app.call_mic_label)
            .child_size(Size {
                width: pts(CALL_LABEL_WIDTH),
                height: pts(info_row_height),
            })
            .child(&app.call_mic_bar)
            .child_size(Size {
                width: Dimension::Auto,
                height: pts(16.0),
            })
            .child_flex_grow(1.0)
            .child_align_self(AlignSelf::Center)
            .child_margin(rect_pts(gap, 0.0, 0.0, 0.0))
    })?;

    let call_actions_row = build_row(w, |b| {
        b.child(&app.deafen_button)
            .child_size(Size {
                width: pts(130.0),
                height: pts(ACTION_HEIGHT),
            })
            .child(&app.disconnect_button)
            .child_size(Size {
                width: Dimension::Auto,
                height: pts(ACTION_HEIGHT),
            })
            .child_flex_grow(1.0)
            .child_margin(rect_pts(gap, 0.0, 0.0, 0.0))
    })?;

    let call_layout = nwg::FlexboxLayout::default();
    nwg::FlexboxLayout::builder()
        .parent(w)
        .flex_direction(FlexDirection::Column)
        .align_items(AlignItems::Stretch)
        .auto_size(false)
        .auto_spacing(None)
        .padding(rect_pts(16.0, 16.0, 14.0, 14.0))
        .child(&app.call_section_info)
        .child_size(Size {
            width: Dimension::Auto,
            height: pts(HEADER_HEIGHT),
        })
        .child_layout(&call_session_row)
        .child_size(Size {
            width: Dimension::Auto,
            height: pts(info_row_height),
        })
        .child_margin(row_margin(row_gap))
        .child_layout(&call_input_row)
        .child_size(Size {
            width: Dimension::Auto,
            height: pts(info_row_height),
        })
        .child_margin(row_margin(4.0))
        .child_layout(&call_output_row)
        .child_size(Size {
            width: Dimension::Auto,
            height: pts(info_row_height),
        })
        .child_margin(row_margin(4.0))
        .child(&app.roster_caption)
        .child_size(Size {
            width: Dimension::Auto,
            height: pts(HEADER_HEIGHT),
        })
        .child_margin(row_margin(section_gap))
        .child(&app.roster_list)
        .child_size(Size {
            width: Dimension::Auto,
            height: Dimension::Auto,
        })
        .child_min_size(Size {
            width: Dimension::Auto,
            height: pts(140.0),
        })
        .child_flex_grow(1.0)
        .child_margin(row_margin(row_gap))
        .child_layout(&peer_controls_row)
        .child_size(Size {
            width: Dimension::Auto,
            height: pts(ROW_HEIGHT),
        })
        .child_margin(row_margin(row_gap))
        .child(&app.mic_button)
        .child_size(Size {
            width: Dimension::Auto,
            height: pts(84.0),
        })
        .child_margin(row_margin(section_gap))
        .child_layout(&call_mic_row)
        .child_size(Size {
            width: Dimension::Auto,
            height: pts(info_row_height),
        })
        .child_margin(row_margin(8.0))
        .child(&app.call_hint_label)
        .child_size(Size {
            width: Dimension::Auto,
            height: pts(22.0),
        })
        .child_margin(row_margin(4.0))
        .child_layout(&call_actions_row)
        .child_size(Size {
            width: Dimension::Auto,
            height: pts(ACTION_HEIGHT),
        })
        .child_margin(row_margin(10.0))
        .build(&call_layout)?;

    Ok((setup_layout, call_layout))
}

/// Show or hide one control.
fn show(handle: &nwg::ControlHandle, visible: bool) {
    use winapi::um::winuser::{ShowWindow, SW_HIDE, SW_SHOW};
    if let Some(hwnd) = handle.hwnd() {
        // SAFETY: `hwnd` is a live control handle owned by this UI.
        unsafe {
            ShowWindow(hwnd, if visible { SW_SHOW } else { SW_HIDE });
        }
    }
}

fn checkbox_state(checked: bool) -> nwg::CheckBoxState {
    if checked {
        nwg::CheckBoxState::Checked
    } else {
        nwg::CheckBoxState::Unchecked
    }
}

fn is_checked(checkbox: &nwg::CheckBox) -> bool {
    checkbox.check_state() == nwg::CheckBoxState::Checked
}

/// Toggle the transmit (mute) flag and repaint the (owner-drawn) mic button.
fn toggle_recording(recording: &AtomicBool, mic_hwnd: winapi::shared::windef::HWND) {
    recording.fetch_xor(true, Ordering::Relaxed);
    // SAFETY: `mic_hwnd` is a live window handle owned by the UI.
    unsafe {
        winapi::um::winuser::InvalidateRect(mic_hwnd, std::ptr::null(), 1);
    }
}

/// Build the window, populate the selectors, and enter the event loop.
pub fn run() {
    rumble_app::logging::init_gui();
    nwg::init().expect("failed to initialize native-windows-gui");

    let mut default_font = nwg::Font::default();
    if nwg::Font::builder()
        .family("Segoe UI")
        .size(16)
        .build(&mut default_font)
        .is_ok()
    {
        nwg::Font::set_global_default(Some(default_font));
    }

    // Load persisted settings (servers, selection, name, hotkey) into the state.
    let initial = RumbleApp {
        state: std::rc::Rc::new(std::cell::RefCell::new(config::load())),
        ..Default::default()
    };
    let app = RumbleApp::build_ui(initial).expect("failed to build the UI");

    // Bind the responsive flexbox layouts for both Setup and In-Call screens.
    let _layouts = build_layouts(&app).expect("failed to build window layouts");

    // Set crisp titlebar (ICON_SMALL) and taskbar/Alt+Tab (ICON_BIG) window icons.
    let _icons = apply_window_icons(&app.window.handle);

    // Populate the device selectors, restoring persisted selections or defaults.
    app.on_refresh_devices();

    // Owner-draw the mic button (red while recording), bind the global hotkey,
    // and enforce a sensible minimum window size.
    let _hooks = setup_window_hooks(
        &app.window.handle,
        &app.mic_button.handle,
        app.recording.clone(),
        app.in_call.clone(),
    );

    app.reload_server_list();
    app.reload_setup_controls();
    app.refresh_start_buttons();
    app.reapply_hotkey();

    // Choose the screen before revealing the window, so the in-call controls are
    // never briefly drawn over the setup ones.
    app.show_screen(false);
    app.window.set_visible(true);

    nwg::dispatch_thread_events();
}

/// Packs an R/G/B triple into a Win32 `COLORREF` (0x00BBGGRR).
fn rgb(r: u8, g: u8, b: u8) -> u32 {
    (r as u32) | ((g as u32) << 8) | ((b as u32) << 16)
}

/// RAII owner for the window's `ICON_BIG` and `ICON_SMALL` handles.
struct WindowIcons {
    big: winapi::shared::windef::HICON,
    small: winapi::shared::windef::HICON,
}

impl Drop for WindowIcons {
    fn drop(&mut self) {
        // SAFETY: handles were created by `CreateIconFromResourceEx` and are
        // no longer needed once the window's event loop has exited.
        unsafe {
            if !self.big.is_null() {
                winapi::um::winuser::DestroyIcon(self.big);
            }
            if !self.small.is_null() {
                winapi::um::winuser::DestroyIcon(self.small);
            }
        }
    }
}

/// Decode the best-fitting frames from the embedded `rumble.ico` and attach
/// them to the window for both the title bar (`ICON_SMALL`) and the taskbar /
/// Alt+Tab switcher (`ICON_BIG`).
fn apply_window_icons(window: &nwg::ControlHandle) -> WindowIcons {
    use winapi::um::winuser::{
        CreateIconFromResourceEx, GetSystemMetrics, SendMessageW, ICON_BIG, ICON_SMALL, SM_CXICON,
        SM_CXSMICON, WM_SETICON,
    };

    const APP_ICON_ICO: &[u8] = include_bytes!("../../packaging/windows/rumble.ico");

    let mut icons = WindowIcons {
        big: std::ptr::null_mut(),
        small: std::ptr::null_mut(),
    };
    let Some(hwnd) = window.hwnd() else {
        return icons;
    };

    // SAFETY: `GetSystemMetrics` and `CreateIconFromResourceEx` take plain
    // integers and a valid slice from `APP_ICON_ICO`; `hwnd` is a live window.
    unsafe {
        let big_px = GetSystemMetrics(SM_CXICON).max(32);
        let small_px = GetSystemMetrics(SM_CXSMICON).max(16);

        if let Some(frame) = pick_ico_frame(APP_ICON_ICO, big_px as u32) {
            icons.big = CreateIconFromResourceEx(
                frame.as_ptr() as *mut u8,
                frame.len() as u32,
                1,
                0x0003_0000,
                big_px,
                big_px,
                0,
            );
            if !icons.big.is_null() {
                SendMessageW(hwnd, WM_SETICON, ICON_BIG as usize, icons.big as isize);
            }
        }

        if let Some(frame) = pick_ico_frame(APP_ICON_ICO, small_px as u32) {
            icons.small = CreateIconFromResourceEx(
                frame.as_ptr() as *mut u8,
                frame.len() as u32,
                1,
                0x0003_0000,
                small_px,
                small_px,
                0,
            );
            if !icons.small.is_null() {
                SendMessageW(hwnd, WM_SETICON, ICON_SMALL as usize, icons.small as isize);
            }
        }
    }

    icons
}

/// Select the payload bytes of the smallest `.ico` frame at least `target_px`
/// wide (or the largest available frame if all frames are smaller).
fn pick_ico_frame(ico: &[u8], target_px: u32) -> Option<&[u8]> {
    if ico.len() < 6 {
        return None;
    }
    let reserved = u16::from_le_bytes([ico[0], ico[1]]);
    let icon_type = u16::from_le_bytes([ico[2], ico[3]]);
    let count = u16::from_le_bytes([ico[4], ico[5]]) as usize;
    if reserved != 0 || icon_type != 1 || count == 0 || ico.len() < 6 + count * 16 {
        return None;
    }

    let mut best_ge: Option<(u32, &[u8])> = None;
    let mut largest: Option<(u32, &[u8])> = None;

    for i in 0..count {
        let entry = &ico[6 + i * 16..6 + (i + 1) * 16];
        let width = if entry[0] == 0 { 256 } else { entry[0] as u32 };
        let size = u32::from_le_bytes([entry[8], entry[9], entry[10], entry[11]]) as usize;
        let offset = u32::from_le_bytes([entry[12], entry[13], entry[14], entry[15]]) as usize;
        let end = offset.checked_add(size)?;
        let payload = ico.get(offset..end)?;

        if width >= target_px && best_ge.is_none_or(|(w, _)| width < w) {
            best_ge = Some((width, payload));
        }
        if largest.is_none_or(|(w, _)| width > w) {
            largest = Some((width, payload));
        }
    }

    best_ge.or(largest).map(|(_, bytes)| bytes)
}

/// Switch the mic button to owner-draw and install a raw handler for
/// `WM_DRAWITEM` (paint the button), `WM_HOTKEY` (toggle recording), and
/// `WM_GETMINMAXINFO` (enforce minimum window size).
fn setup_window_hooks(
    window: &nwg::ControlHandle,
    mic: &nwg::ControlHandle,
    recording: Arc<AtomicBool>,
    in_call: Arc<AtomicBool>,
) -> nwg::RawEventHandler {
    use winapi::um::wingdi::{
        CreateSolidBrush, DeleteObject, SetBkMode, SetTextColor, TRANSPARENT,
    };
    use winapi::um::winuser::{
        DrawTextW, FillRect, GetWindowLongPtrW, InvalidateRect, SetWindowLongPtrW, BS_OWNERDRAW,
        DRAWITEMSTRUCT, DT_CENTER, DT_SINGLELINE, DT_VCENTER, GWL_STYLE, MINMAXINFO, WM_DRAWITEM,
        WM_GETMINMAXINFO, WM_HOTKEY,
    };

    let mic_hwnd = mic.hwnd().expect("mic button has no handle");

    // Make the mic button owner-drawn: replace its low-nibble type bits.
    // SAFETY: `mic_hwnd` is a live button handle owned by this UI.
    unsafe {
        let style = GetWindowLongPtrW(mic_hwnd, GWL_STYLE);
        let owner_draw = (style & !0xF) | (BS_OWNERDRAW as isize);
        SetWindowLongPtrW(mic_hwnd, GWL_STYLE, owner_draw);
        InvalidateRect(mic_hwnd, std::ptr::null(), 1);
    }

    // Arbitrary unique id for this raw handler on the window.
    const WINDOW_HOOK_ID: usize = 0x00B1_0001;
    nwg::bind_raw_event_handler(window, WINDOW_HOOK_ID, move |_hwnd, msg, wparam, lparam| {
        if msg == WM_GETMINMAXINFO {
            let mmi = lparam as *mut MINMAXINFO;
            if !mmi.is_null() {
                // SAFETY: for WM_GETMINMAXINFO, lparam points at a writable MINMAXINFO.
                unsafe {
                    (*mmi).ptMinTrackSize.x = MIN_WINDOW_WIDTH;
                    (*mmi).ptMinTrackSize.y = MIN_WINDOW_HEIGHT;
                }
                return Some(0);
            }
            return None;
        }
        if msg == WM_HOTKEY && wparam as i32 == HOTKEY_ID {
            if in_call.load(Ordering::Relaxed) {
                toggle_recording(&recording, mic_hwnd);
            }
            return Some(0);
        }
        if msg != WM_DRAWITEM {
            return None;
        }
        let dis = lparam as *const DRAWITEMSTRUCT;
        if dis.is_null() {
            return None;
        }
        // SAFETY: for WM_DRAWITEM, lparam points at a valid DRAWITEMSTRUCT.
        let dis = unsafe { &*dis };
        if dis.hwndItem != mic_hwnd {
            return None;
        }

        let (bg, label) = if recording.load(Ordering::Relaxed) {
            (
                rgb(200, 32, 32),
                "\u{25CF}  Recording \u{2014} click to stop",
            )
        } else {
            (rgb(60, 130, 74), "\u{1F3A4}  Start microphone")
        };

        // SAFETY: `dis.hDC` is a valid device context for the duration of the
        // WM_DRAWITEM message; the GDI objects created here are freed before we
        // return.
        unsafe {
            let brush = CreateSolidBrush(bg);
            FillRect(dis.hDC, &dis.rcItem, brush);
            DeleteObject(brush as _);

            SetBkMode(dis.hDC, TRANSPARENT as i32);
            SetTextColor(dis.hDC, rgb(255, 255, 255));

            let mut rc = dis.rcItem;
            let text: Vec<u16> = label.encode_utf16().chain(std::iter::once(0)).collect();
            DrawTextW(
                dis.hDC,
                text.as_ptr(),
                -1,
                &mut rc,
                DT_CENTER | DT_VCENTER | DT_SINGLELINE,
            );
        }
        Some(1)
    })
    .expect("failed to bind the window hook handler")
}
