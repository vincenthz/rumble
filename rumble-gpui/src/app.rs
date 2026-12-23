//! The gpui window for macOS and Linux, showing Setup when idle and In-Call
//! while hosting or connected.
//!
//! Network connection runs asynchronously on gpui's background executor so an
//! unreachable server never freezes the window; once connected, the `!Send`
//! `cpal` audio streams are attached on the UI thread.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui::prelude::*;
use gpui::{div, px, App, Context, Entity, FontWeight, SharedString, Subscription, Task, Window};
use gpui_component::button::{Button, ButtonVariants};
use gpui_component::checkbox::Checkbox;
use gpui_component::input::{Input, InputEvent, InputState};
use gpui_component::select::{Select, SelectEvent, SelectState};
use gpui_component::{ActiveTheme, Disableable, IndexPath, Sizable};

use rumble_app::state::{AppState, Key, Server, DEFAULT_PORT};
use rumble_app::{config, devices, ConnectedLink, DiscoveredServer, LanScanner, MicTest, Session};
use rumble_proto::SessionEvent;

use crate::hotkey::GlobalHotkey;

/// Poll interval while in a call (responsive speaker indicator + smooth VU bar).
const CALL_REFRESH_INTERVAL: Duration = Duration::from_millis(100);
/// How often to refresh discovered LAN hosts while idle on Setup.
const DISCOVERY_INTERVAL: Duration = Duration::from_secs(1);

/// The width of a form label column, so the controls beside them line up.
const LABEL_WIDTH: f32 = 116.0;

type Devices = Vec<String>;

#[derive(Clone, PartialEq)]
struct RosterRow {
    id: u32,
    name: SharedString,
    talking: bool,
    is_you: bool,
    muted: bool,
    gain_pct: u32,
}

pub struct RumbleApp {
    state: AppState,
    session: Option<Session>,
    /// Active local mic-to-speaker loopback test while on Setup.
    mic_test: Option<MicTest>,
    /// True while a background TCP handshake / connect is in flight.
    connecting: bool,
    /// Shared microphone transmit flag read by the encoder thread and hotkey.
    recording: Arc<AtomicBool>,
    /// True only while a session is active, guarding the global hotkey.
    in_call: Arc<AtomicBool>,
    /// Shared Push-to-Talk vs Toggle flag read by the global hotkey callback.
    push_to_talk: Arc<AtomicBool>,

    hotkey: Option<GlobalHotkey>,
    hotkey_error: Option<String>,

    /// Best-effort LAN beacon scanner active while on Setup.
    scanner: Option<LanScanner>,
    discovered: Vec<DiscoveredServer>,
    last_discovery_poll: Instant,

    name_input: Entity<InputState>,
    host_port_input: Entity<InputState>,
    password_input: Entity<InputState>,
    new_host_input: Entity<InputState>,
    new_port_input: Entity<InputState>,

    input_select: Entity<SelectState<Devices>>,
    output_select: Entity<SelectState<Devices>>,
    key_select: Entity<SelectState<Devices>>,

    shown_roster: Vec<RosterRow>,
    shown_recording: bool,
    shown_deafened: bool,
    /// Quantized mic VU level (`0..=20`) to avoid redundant repaints when silent.
    shown_mic_bars: u8,
    shown_test_bars: u8,
    shown_test_talking: bool,

    notice: Option<String>,

    _subscriptions: Vec<Subscription>,
    _device_subs: Vec<Subscription>,
    _refresh: Task<()>,
    _connect_task: Option<Task<()>>,
}

impl RumbleApp {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let state = config::load();
        let recording = Arc::new(AtomicBool::new(false));
        let in_call = Arc::new(AtomicBool::new(false));
        let push_to_talk = Arc::new(AtomicBool::new(state.push_to_talk));

        let name_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("shown to other participants")
                .default_value(state.name.clone())
        });
        let host_port_input =
            cx.new(|cx| InputState::new(window, cx).default_value(state.host_port.to_string()));
        let password_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("optional room password"));
        let new_host_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("192.168.1.10 or host.local"));
        let new_port_input =
            cx.new(|cx| InputState::new(window, cx).default_value(DEFAULT_PORT.to_string()));

        let (input_select, output_select) = build_device_selects(
            state.input_device.as_deref(),
            state.output_device.as_deref(),
            window,
            cx,
        );
        let key_select = {
            let keys = Key::choices();
            let selected = keys
                .iter()
                .position(|k| *k == state.hotkey.key)
                .map(IndexPath::new);
            let items: Devices = keys.iter().map(Key::name).collect();
            cx.new(|cx| SelectState::new(items, selected, window, cx).searchable(true))
        };

        let subscriptions = vec![
            cx.subscribe(&name_input, |this, input, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    this.state.name = input.read(cx).value().to_string();
                    this.persist();
                }
            }),
            cx.subscribe(&host_port_input, |this, input, event: &InputEvent, cx| {
                if !matches!(event, InputEvent::Change) {
                    return;
                }
                let raw = input.read(cx).value().trim().to_string();
                match raw.parse::<u16>() {
                    Ok(port) if port != 0 => {
                        this.state.host_port = port;
                        this.persist();
                        if this
                            .notice
                            .as_deref()
                            .is_some_and(|n| n.starts_with("Host port"))
                        {
                            this.notice = None;
                            cx.notify();
                        }
                    }
                    _ if !raw.is_empty() => {
                        this.notice =
                            Some("Host port must be a whole number between 1 and 65535.".into());
                        cx.notify();
                    }
                    _ => {}
                }
            }),
            cx.subscribe(&key_select, |this, _, event: &SelectEvent<Devices>, cx| {
                let SelectEvent::Confirm(Some(name)) = event else {
                    return;
                };
                if let Some(key) = Key::from_name(name) {
                    this.state.hotkey.key = key;
                    this.persist();
                    this.reapply_hotkey();
                    cx.notify();
                }
            }),
        ];

        let device_subs = subscribe_device_selects(&input_select, &output_select, cx);

        let (hotkey, hotkey_error) =
            match GlobalHotkey::new(recording.clone(), in_call.clone(), push_to_talk.clone()) {
                Ok(mut grab) => match grab.set(&state.hotkey) {
                    Ok(()) => (Some(grab), None),
                    Err(e) => (Some(grab), Some(format!("{e:#}"))),
                },
                Err(e) => (None, Some(format!("{e:#}"))),
            };

        let scanner = LanScanner::start();

        let refresh = cx.spawn(async move |this, cx| loop {
            cx.background_executor().timer(CALL_REFRESH_INTERVAL).await;
            if this.update(cx, |this, cx| this.tick(cx)).is_err() {
                break;
            }
        });

        Self {
            state,
            session: None,
            mic_test: None,
            connecting: false,
            recording,
            in_call,
            push_to_talk,
            hotkey,
            hotkey_error,
            scanner,
            discovered: Vec::new(),
            last_discovery_poll: Instant::now() - DISCOVERY_INTERVAL,
            name_input,
            host_port_input,
            password_input,
            new_host_input,
            new_port_input,
            input_select,
            output_select,
            key_select,
            shown_roster: Vec::new(),
            shown_recording: false,
            shown_deafened: false,
            shown_mic_bars: 0,
            shown_test_bars: 0,
            shown_test_talking: false,
            notice: None,
            _subscriptions: subscriptions,
            _device_subs: device_subs,
            _refresh: refresh,
            _connect_task: None,
        }
    }

    fn persist(&self) {
        config::save(&self.state);
    }

    fn refresh_devices(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.stop_mic_test();
        let (cur_in, cur_out) = self.selected_devices(cx);
        let pref_in = cur_in.as_deref().or(self.state.input_device.as_deref());
        let pref_out = cur_out.as_deref().or(self.state.output_device.as_deref());
        let (input_select, output_select) = build_device_selects(pref_in, pref_out, window, cx);
        self._device_subs = subscribe_device_selects(&input_select, &output_select, cx);
        self.input_select = input_select;
        self.output_select = output_select;
        cx.notify();
    }

    fn toggle_mic_test(&mut self, cx: &mut Context<Self>) {
        if self.mic_test.is_some() {
            self.stop_mic_test();
            cx.notify();
            return;
        }
        self.start_mic_test(cx);
    }

    fn start_mic_test(&mut self, cx: &mut Context<Self>) {
        if self.connecting || self.session.is_some() {
            return;
        }
        self.stop_mic_test();
        let (input, output) = self.selected_devices(cx);
        let options = self.state.session_options(None);
        match MicTest::start(input.as_deref(), output.as_deref(), options) {
            Ok(test) => {
                self.mic_test = Some(test);
                self.notice = None;
            }
            Err(e) => {
                self.notice = Some(format!("Mic test failed: {e:#}"));
            }
        }
        cx.notify();
    }

    fn stop_mic_test(&mut self) {
        self.mic_test = None;
        self.shown_test_bars = 0;
        self.shown_test_talking = false;
    }

    fn restart_mic_test_if_active(&mut self, cx: &mut Context<Self>) {
        if self.mic_test.is_some() {
            self.start_mic_test(cx);
        }
    }

    // --- Starting and ending a session -------------------------------------

    fn selected_devices(&self, cx: &App) -> (Option<String>, Option<String>) {
        (
            self.input_select.read(cx).selected_value().cloned(),
            self.output_select.read(cx).selected_value().cloned(),
        )
    }

    fn current_password(&self, cx: &App) -> Option<String> {
        let pw = self.password_input.read(cx).value().to_string();
        if pw.is_empty() {
            None
        } else {
            Some(pw)
        }
    }

    fn connect(&mut self, cx: &mut Context<Self>) {
        if self.connecting || self.session.is_some() {
            return;
        }
        let Some(server) = self.state.selected_server() else {
            self.notice =
                Some("Add and select a server to connect to, or host a session here.".into());
            cx.notify();
            return;
        };
        let addr = server.label();
        self.connect_to_addr(addr, cx);
    }

    fn connect_to_addr(&mut self, addr: String, cx: &mut Context<Self>) {
        if self.connecting || self.session.is_some() {
            return;
        }
        self.stop_mic_test();
        let name = self.state.display_name();
        let (input, output) = self.selected_devices(cx);
        let password = self.current_password(cx);
        let options = self.state.session_options(password.clone());

        self.connecting = true;
        self.notice = None;
        cx.notify();

        let task = cx.spawn(async move |this, cx| {
            let connected = cx
                .background_executor()
                .spawn(async move { ConnectedLink::connect(&addr, &name, password) })
                .await;

            let _ = this.update(cx, |this, cx| {
                this.connecting = false;
                match connected.and_then(|link| {
                    Session::attach_connected(
                        link,
                        input.as_deref(),
                        output.as_deref(),
                        this.recording.clone(),
                        options,
                    )
                }) {
                    Ok(session) => this.begin_session(session, cx),
                    Err(e) => {
                        this.notice = Some(format!("Connection failed: {e:#}"));
                        cx.notify();
                    }
                }
            });
        });
        self._connect_task = Some(task);
    }

    fn host(&mut self, cx: &mut Context<Self>) {
        if self.connecting || self.session.is_some() {
            return;
        }
        self.stop_mic_test();
        let raw_port = self.host_port_input.read(cx).value().trim().to_string();
        let port: u16 = match raw_port.parse() {
            Ok(p) if p != 0 => p,
            _ => {
                self.notice = Some("Host port must be a whole number between 1 and 65535.".into());
                cx.notify();
                return;
            }
        };
        self.state.host_port = port;
        self.persist();

        let name = self.state.display_name();
        let (input, output) = self.selected_devices(cx);
        let options = self.state.session_options(self.current_password(cx));

        match Session::host_with_options(
            input.as_deref(),
            output.as_deref(),
            port,
            &name,
            self.recording.clone(),
            options,
        ) {
            Ok(session) => self.begin_session(session, cx),
            Err(e) => self.notice = Some(format!("Could not host: {e:#}")),
        }
        cx.notify();
    }

    fn begin_session(&mut self, session: Session, cx: &mut Context<Self>) {
        self.notice = None;
        self.connecting = false;
        self.recording.store(false, Ordering::Relaxed);
        self.in_call.store(true, Ordering::Relaxed);
        self.session = Some(session);
        self.shown_roster = self.roster_rows();
        self.shown_recording = false;
        self.shown_deafened = false;
        self.shown_mic_bars = 0;
        cx.notify();
    }

    fn end_session(&mut self, reason: Option<String>, cx: &mut Context<Self>) {
        self.in_call.store(false, Ordering::Relaxed);
        self.connecting = false;
        self._connect_task = None;
        self.session = None;
        self.recording.store(false, Ordering::Relaxed);
        self.shown_roster.clear();
        self.shown_recording = false;
        self.shown_deafened = false;
        self.shown_mic_bars = 0;
        self.notice = reason;
        cx.notify();
    }

    fn toggle_mic(&mut self, cx: &mut Context<Self>) {
        if !self.session.as_ref().is_some_and(Session::has_input) {
            return;
        }
        self.recording.fetch_xor(true, Ordering::Relaxed);
        self.shown_recording = self.recording.load(Ordering::Relaxed);
        cx.notify();
    }

    fn toggle_deafen(&mut self, cx: &mut Context<Self>) {
        let Some(session) = self.session.as_ref() else {
            return;
        };
        let next = !session.mixer().is_deafened();
        session.mixer().set_deafened(next);
        self.shown_deafened = next;
        cx.notify();
    }

    fn toggle_peer_mute(&mut self, id: u32, cx: &mut Context<Self>) {
        let Some(session) = self.session.as_ref() else {
            return;
        };
        let muted = session.mixer().is_source_muted(id);
        session.mixer().set_source_muted(id, !muted);
        self.shown_roster = self.roster_rows();
        cx.notify();
    }

    fn adjust_peer_gain(&mut self, id: u32, delta: f32, cx: &mut Context<Self>) {
        let Some(session) = self.session.as_ref() else {
            return;
        };
        let next = ((session.mixer().source_gain(id) + delta) * 4.0).round() / 4.0;
        session.mixer().set_source_gain(id, next);
        self.shown_roster = self.roster_rows();
        cx.notify();
    }

    // --- Servers & LAN Discovery -------------------------------------------

    fn add_server(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let host = self.new_host_input.read(cx).value().trim().to_string();
        if host.is_empty() {
            self.notice = Some("Enter a host: an IP address or hostname.".into());
            cx.notify();
            return;
        }
        let port: u16 = match self.new_port_input.read(cx).value().trim().parse() {
            Ok(port) if port != 0 => port,
            _ => {
                self.notice = Some("Port must be a whole number between 1 and 65535.".into());
                cx.notify();
                return;
            }
        };

        self.state.servers.push(Server { host, port });
        self.state.selected = Some(self.state.servers.len() - 1);
        self.notice = None;
        self.persist();

        self.new_host_input
            .update(cx, |input, cx| input.set_value("", window, cx));
        cx.notify();
    }

    fn join_discovered(&mut self, found: DiscoveredServer, cx: &mut Context<Self>) {
        let host = found.host.to_string();
        let port = found.port;
        if let Some(existing) = self
            .state
            .servers
            .iter()
            .position(|s| s.host == host && s.port == port)
        {
            self.state.selected = Some(existing);
        } else {
            self.state.servers.push(Server { host, port });
            self.state.selected = Some(self.state.servers.len() - 1);
        }
        self.persist();
        self.connect_to_addr(found.address(), cx);
    }

    fn remove_selected_server(&mut self, cx: &mut Context<Self>) {
        let Some(index) = self.state.selected else {
            return;
        };
        if index >= self.state.servers.len() {
            return;
        }
        self.state.servers.remove(index);
        self.state.selected = if self.state.servers.is_empty() {
            None
        } else {
            Some(index.min(self.state.servers.len() - 1))
        };
        self.persist();
        cx.notify();
    }

    fn select_server(&mut self, index: usize, cx: &mut Context<Self>) {
        self.state.selected = Some(index);
        self.persist();
        cx.notify();
    }

    // --- Hotkey & Audio Toggles --------------------------------------------

    fn reapply_hotkey(&mut self) {
        let Some(grab) = self.hotkey.as_mut() else {
            return;
        };
        self.hotkey_error = grab.set(&self.state.hotkey).err().map(|e| format!("{e:#}"));
    }

    fn set_modifier(&mut self, which: Modifier, on: bool, cx: &mut Context<Self>) {
        let hotkey = &mut self.state.hotkey;
        match which {
            Modifier::Ctrl => hotkey.ctrl = on,
            Modifier::Alt => hotkey.alt = on,
            Modifier::Shift => hotkey.shift = on,
            Modifier::Meta => hotkey.meta = on,
        }
        self.persist();
        self.reapply_hotkey();
        cx.notify();
    }

    fn set_push_to_talk(&mut self, on: bool, cx: &mut Context<Self>) {
        self.state.push_to_talk = on;
        self.push_to_talk.store(on, Ordering::Relaxed);
        self.persist();
        cx.notify();
    }

    fn set_vad_enabled(&mut self, on: bool, cx: &mut Context<Self>) {
        self.state.vad_enabled = on;
        self.persist();
        self.restart_mic_test_if_active(cx);
        cx.notify();
    }

    fn set_denoise(&mut self, on: bool, cx: &mut Context<Self>) {
        self.state.denoise = on;
        self.persist();
        self.restart_mic_test_if_active(cx);
        cx.notify();
    }

    fn hotkey_hint(&self) -> String {
        let hotkey = &self.state.hotkey;
        let mode = if self.state.push_to_talk {
            "hold to talk"
        } else {
            "toggle"
        };
        if let Some(error) = &self.hotkey_error {
            return format!("Recording hotkey unavailable: {error}");
        }
        if !hotkey.has_modifier() {
            return "Recording hotkey: none (choose a modifier)".to_string();
        }
        match self
            .hotkey
            .as_ref()
            .is_some_and(GlobalHotkey::is_registered)
        {
            true => format!("Recording hotkey ({mode}): {}", hotkey.label()),
            false => format!("Recording hotkey {} is not active", hotkey.label()),
        }
    }

    // --- Polling -----------------------------------------------------------

    fn tick(&mut self, cx: &mut Context<Self>) {
        if self.session.is_none() {
            let mut changed = false;
            if let Some(test) = &self.mic_test {
                if !test.is_live() {
                    self.stop_mic_test();
                    self.notice = Some("Mic test stopped unexpectedly.".into());
                    changed = true;
                } else {
                    let bars = ((test.mic_level() * 60.0).min(20.0)).round() as u8;
                    let talking = test.is_talking();
                    if bars != self.shown_test_bars || talking != self.shown_test_talking {
                        self.shown_test_bars = bars;
                        self.shown_test_talking = talking;
                        changed = true;
                    }
                }
            }
            if self.last_discovery_poll.elapsed() >= DISCOVERY_INTERVAL {
                self.last_discovery_poll = Instant::now();
                if let Some(scanner) = &self.scanner {
                    let found = scanner.discovered();
                    if found != self.discovered {
                        self.discovered = found;
                        changed = true;
                    }
                }
            }
            if changed {
                cx.notify();
            }
            return;
        }

        let ended = {
            let session = self.session.as_ref().expect("checked just above");
            let reported = session
                .drain_events()
                .into_iter()
                .find_map(|event| match event {
                    SessionEvent::Disconnected { reason } => Some(reason),
                    _ => None,
                });
            match reported {
                Some(reason) => Some(reason),
                None if !session.is_live() => {
                    Some("The session is no longer available.".to_string())
                }
                None => None,
            }
        };

        if let Some(reason) = ended {
            self.end_session(Some(reason), cx);
            return;
        }

        let rows = self.roster_rows();
        let recording = self.recording.load(Ordering::Relaxed);
        let (deafened, mic_bars) = {
            let session = self.session.as_ref().expect("checked just above");
            let bars = ((session.mic_level() * 60.0).min(20.0)).round() as u8;
            (session.mixer().is_deafened(), bars)
        };
        if rows != self.shown_roster
            || recording != self.shown_recording
            || deafened != self.shown_deafened
            || mic_bars != self.shown_mic_bars
        {
            self.shown_roster = rows;
            self.shown_recording = recording;
            self.shown_deafened = deafened;
            self.shown_mic_bars = mic_bars;
            cx.notify();
        }
    }

    fn roster_rows(&self) -> Vec<RosterRow> {
        let Some(session) = self.session.as_ref() else {
            return Vec::new();
        };
        let entries = session.roster();
        let mut counts: HashMap<&str, usize> = HashMap::new();
        for e in &entries {
            *counts.entry(e.name.as_str()).or_insert(0) += 1;
        }
        entries
            .iter()
            .map(|entry| {
                let display: SharedString =
                    if counts.get(entry.name.as_str()).copied().unwrap_or(0) > 1 {
                        format!("{} (#{})", entry.name, entry.id).into()
                    } else {
                        SharedString::new(entry.name.as_str())
                    };
                RosterRow {
                    id: entry.id,
                    name: display,
                    talking: entry.talking,
                    is_you: entry.is_you,
                    muted: entry.muted,
                    gain_pct: (entry.gain * 100.0).round() as u32,
                }
            })
            .collect()
    }
}

// ---------------------------------------------------------------------------
// Helpers for device selectors
// ---------------------------------------------------------------------------

fn build_device_selects(
    preferred_in: Option<&str>,
    preferred_out: Option<&str>,
    window: &mut Window,
    cx: &mut Context<RumbleApp>,
) -> (Entity<SelectState<Devices>>, Entity<SelectState<Devices>>) {
    let inputs = devices::input_device_names();
    let in_row = preferred_in
        .and_then(|name| inputs.iter().position(|n| n == name))
        .or_else(|| devices::default_input_row(&inputs))
        .map(IndexPath::new);
    let input_select = cx.new(|cx| SelectState::new(inputs, in_row, window, cx).searchable(true));

    let outputs = devices::output_device_names();
    let out_row = preferred_out
        .and_then(|name| outputs.iter().position(|n| n == name))
        .or_else(|| devices::default_output_row(&outputs))
        .map(IndexPath::new);
    let output_select =
        cx.new(|cx| SelectState::new(outputs, out_row, window, cx).searchable(true));

    (input_select, output_select)
}

fn subscribe_device_selects(
    input_select: &Entity<SelectState<Devices>>,
    output_select: &Entity<SelectState<Devices>>,
    cx: &mut Context<RumbleApp>,
) -> Vec<Subscription> {
    vec![
        cx.subscribe(input_select, |this, _, event: &SelectEvent<Devices>, cx| {
            let SelectEvent::Confirm(name) = event;
            this.state.input_device = name.clone();
            this.persist();
            this.restart_mic_test_if_active(cx);
        }),
        cx.subscribe(
            output_select,
            |this, _, event: &SelectEvent<Devices>, cx| {
                let SelectEvent::Confirm(name) = event;
                this.state.output_device = name.clone();
                this.persist();
                this.restart_mic_test_if_active(cx);
            },
        ),
    ]
}

// ---------------------------------------------------------------------------
// Rendering
// ---------------------------------------------------------------------------

impl Render for RumbleApp {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let body = match self.session.is_some() {
            true => self.render_call(window, cx).into_any_element(),
            false => self.render_setup(window, cx).into_any_element(),
        };

        div()
            .id("root-scroll")
            .flex()
            .flex_col()
            .gap_3()
            .p_4()
            .size_full()
            .overflow_y_scroll()
            .bg(cx.theme().background)
            .text_color(cx.theme().foreground)
            .text_sm()
            .font_family(cx.theme().font_family.clone())
            .children(self.render_notice(cx))
            .child(body)
    }
}

impl RumbleApp {
    fn render_notice(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let notice = self.notice.clone()?;
        Some(
            div()
                .id("notice")
                .flex()
                .gap_2()
                .items_start()
                .p_2()
                .rounded(cx.theme().radius)
                .border_1()
                .border_color(cx.theme().danger)
                .text_color(cx.theme().danger)
                .cursor_pointer()
                .child(notice)
                .on_click(cx.listener(|this, _, _, cx| {
                    this.notice = None;
                    cx.notify();
                })),
        )
    }

    // --- Setup screen ------------------------------------------------------

    fn render_setup(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let has_server = self.state.selected_server().is_some();
        let busy = self.connecting;

        div()
            .flex()
            .flex_col()
            .gap_3()
            .child(field("Your name", Input::new(&self.name_input), cx))
            .child(field(
                "Listen on port",
                div().w(px(90.0)).child(Input::new(&self.host_port_input)),
                cx,
            ))
            .child(field("Room password", Input::new(&self.password_input), cx))
            .child(field("Input", Select::new(&self.input_select), cx))
            .child(field(
                "Output",
                div()
                    .flex()
                    .gap_2()
                    .items_center()
                    .child(div().flex_1().child(Select::new(&self.output_select)))
                    .child(
                        Button::new("refresh-devices")
                            .ghost()
                            .small()
                            .label("Refresh")
                            .on_click(
                                cx.listener(|this, _, window, cx| this.refresh_devices(window, cx)),
                            ),
                    ),
                cx,
            ))
            .child(self.render_audio_options(cx))
            .child(self.render_servers(cx))
            .children(self.render_discovered(cx))
            .child(self.render_hotkey_picker(cx))
            .child(
                div()
                    .flex()
                    .gap_2()
                    .child(
                        Button::new("connect")
                            .primary()
                            .label(if busy { "Connecting…" } else { "Connect" })
                            .disabled(!has_server || busy)
                            .on_click(cx.listener(|this, _, _, cx| this.connect(cx))),
                    )
                    .child(
                        Button::new("host")
                            .label("Host a session")
                            .disabled(busy)
                            .on_click(cx.listener(|this, _, _, cx| this.host(cx))),
                    ),
            )
    }

    fn render_audio_options(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let testing = self.mic_test.is_some();
        let busy = self.connecting;
        let test_info = self
            .mic_test
            .as_ref()
            .map(|t| format!("{} \u{2192} {}", t.input_label(), t.output_label()));
        let test_bars = self.shown_test_bars;
        let test_talking = self.shown_test_talking;
        let meter_fill = test_bars as f32 / 20.0;

        div()
            .flex()
            .flex_col()
            .gap_2()
            .child(
                div()
                    .flex()
                    .gap_4()
                    .flex_wrap()
                    .items_center()
                    .child(
                        Checkbox::new("denoise")
                            .label("Noise suppression")
                            .checked(self.state.denoise)
                            .on_click(cx.listener(|this, checked: &bool, _, cx| {
                                this.set_denoise(*checked, cx)
                            })),
                    )
                    .child(
                        Checkbox::new("vad")
                            .label("Voice-activity gate")
                            .checked(self.state.vad_enabled)
                            .on_click(cx.listener(|this, checked: &bool, _, cx| {
                                this.set_vad_enabled(*checked, cx)
                            })),
                    )
                    .child(
                        Button::new("test-mic")
                            .small()
                            .label(if testing { "Stop mic test" } else { "Test mic" })
                            .disabled(busy)
                            .on_click(cx.listener(|this, _, _, cx| this.toggle_mic_test(cx))),
                    ),
            )
            .when_some(test_info, |parent, info| {
                parent.child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .p_2()
                        .rounded(cx.theme().radius)
                        .border_1()
                        .border_color(cx.theme().border)
                        .child(
                            div()
                                .flex()
                                .gap_2()
                                .items_center()
                                .child(div().w(px(20.0)).child(if test_talking {
                                    "\u{1F50A}"
                                } else {
                                    "\u{1F3A4}"
                                }))
                                .child(
                                    div()
                                        .flex_1()
                                        .h(px(8.0))
                                        .rounded(cx.theme().radius)
                                        .bg(cx.theme().muted)
                                        .child(
                                            div()
                                                .h_full()
                                                .w(gpui::relative(meter_fill))
                                                .rounded(cx.theme().radius)
                                                .bg(if test_talking {
                                                    gpui::rgb(0x3C824A)
                                                } else {
                                                    gpui::rgb(0x888888)
                                                }),
                                        ),
                                ),
                        )
                        .child(div().text_color(cx.theme().muted_foreground).child(info)),
                )
            })
    }

    fn render_discovered(&mut self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        if self.discovered.is_empty() {
            return None;
        }
        let busy = self.connecting;
        let items: Vec<_> = self
            .discovered
            .iter()
            .enumerate()
            .map(|(index, found)| {
                let entry = found.clone();
                let lock = if found.auth_required { " [pw]" } else { "" };
                let label = format!("{} — {}{lock}", found.name, found.address());
                div()
                    .id(("lan", index))
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .px_2()
                    .py_1()
                    .child(div().flex_1().child(label))
                    .child(
                        Button::new(("lan-join", index))
                            .small()
                            .label("Join")
                            .disabled(busy)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.join_discovered(entry.clone(), cx)
                            })),
                    )
            })
            .collect();

        Some(
            div()
                .flex()
                .flex_col()
                .gap_1()
                .child(caption("Discovered on LAN", cx))
                .child(
                    div()
                        .id("lan-list")
                        .flex()
                        .flex_col()
                        .max_h(px(110.0))
                        .overflow_y_scroll()
                        .p_1()
                        .rounded(cx.theme().radius)
                        .border_1()
                        .border_color(cx.theme().border)
                        .children(items),
                ),
        )
    }

    fn render_servers(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let selected = self.state.selected;
        let rows: Vec<_> = self
            .state
            .servers
            .iter()
            .enumerate()
            .map(|(index, server)| {
                let is_selected = selected == Some(index);
                div()
                    .id(("server", index))
                    .px_2()
                    .py_1()
                    .rounded(cx.theme().radius)
                    .cursor_pointer()
                    .when(is_selected, |row| {
                        row.bg(cx.theme().accent).text_color(cx.theme().foreground)
                    })
                    .hover(|row| row.bg(cx.theme().muted))
                    .child(server.display())
                    .on_click(cx.listener(move |this, _, _, cx| this.select_server(index, cx)))
            })
            .collect();

        div()
            .flex()
            .flex_col()
            .gap_2()
            .child(caption("Servers to connect to", cx))
            .child(
                div()
                    .id("server-list")
                    .flex()
                    .flex_col()
                    .gap_px()
                    .min_h(px(84.0))
                    .max_h(px(140.0))
                    .overflow_y_scroll()
                    .p_1()
                    .rounded(cx.theme().radius)
                    .border_1()
                    .border_color(cx.theme().border)
                    .when(rows.is_empty(), |list| {
                        list.child(
                            div()
                                .px_2()
                                .py_1()
                                .text_color(cx.theme().muted_foreground)
                                .child("No servers yet — add one below."),
                        )
                    })
                    .children(rows),
            )
            .child(
                div()
                    .flex()
                    .gap_2()
                    .items_center()
                    .child(div().flex_1().child(Input::new(&self.new_host_input)))
                    .child(div().w(px(80.0)).child(Input::new(&self.new_port_input)))
                    .child(
                        Button::new("add-server").label("Add").on_click(
                            cx.listener(|this, _, window, cx| this.add_server(window, cx)),
                        ),
                    )
                    .child(
                        Button::new("remove-server")
                            .ghost()
                            .label("Remove")
                            .disabled(self.state.selected.is_none())
                            .on_click(
                                cx.listener(|this, _, _, cx| this.remove_selected_server(cx)),
                            ),
                    ),
            )
    }

    fn render_hotkey_picker(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let hotkey = self.state.hotkey;
        let modifier = |id: &'static str,
                        label: &'static str,
                        which: Modifier,
                        on: bool,
                        cx: &mut Context<Self>| {
            Checkbox::new(id)
                .label(label)
                .checked(on)
                .on_click(cx.listener(move |this, checked: &bool, _, cx| {
                    this.set_modifier(which, *checked, cx)
                }))
        };

        div()
            .flex()
            .flex_col()
            .gap_2()
            .child(caption("Recording hotkey", cx))
            .child(
                div()
                    .flex()
                    .gap_4()
                    .items_center()
                    .flex_wrap()
                    .child(modifier("ctrl", "Ctrl", Modifier::Ctrl, hotkey.ctrl, cx))
                    .child(modifier(
                        "alt",
                        rumble_app::state::ALT_NAME,
                        Modifier::Alt,
                        hotkey.alt,
                        cx,
                    ))
                    .child(modifier(
                        "shift",
                        "Shift",
                        Modifier::Shift,
                        hotkey.shift,
                        cx,
                    ))
                    .child(modifier(
                        "meta",
                        rumble_app::state::META_NAME,
                        Modifier::Meta,
                        hotkey.meta,
                        cx,
                    ))
                    .child(
                        div()
                            .w(px(96.0))
                            .child(Select::new(&self.key_select).small()),
                    ),
            )
            .child(
                Checkbox::new("ptt")
                    .label("Push-to-Talk (hold hotkey to transmit)")
                    .checked(self.state.push_to_talk)
                    .on_click(cx.listener(|this, checked: &bool, _, cx| {
                        this.set_push_to_talk(*checked, cx)
                    })),
            )
            .child(
                div()
                    .text_color(match self.hotkey_error.is_some() {
                        true => cx.theme().danger,
                        false => cx.theme().muted_foreground,
                    })
                    .child(self.hotkey_hint()),
            )
    }

    // --- In-call screen ----------------------------------------------------

    fn render_call(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let session = self
            .session
            .as_ref()
            .expect("the in-call screen is only rendered with a session");
        let (label, input, output, has_input) = (
            session.label().to_string(),
            session.input_label(),
            session.output_label(),
            session.has_input(),
        );
        let hosting = label.starts_with("hosting");
        let recording = self.shown_recording;
        let deafened = self.shown_deafened;
        let mic_bars = self.shown_mic_bars;

        let rows: Vec<_> = self
            .shown_roster
            .iter()
            .enumerate()
            .map(|(index, row)| {
                let peer_id = row.id;
                let muted = row.muted;
                let gain_label = format!("{}%", row.gain_pct);
                div()
                    .id(("participant", index))
                    .flex()
                    .gap_2()
                    .items_center()
                    .px_2()
                    .py_1()
                    .child(
                        div()
                            .w(px(20.0))
                            .child(if row.talking { "\u{1F50A}" } else { "" }),
                    )
                    .child(div().flex_1().child(row.name.clone()))
                    .when(row.is_you, |r| {
                        r.child(div().text_color(cx.theme().muted_foreground).child("(you)"))
                    })
                    .when(!row.is_you, |r| {
                        r.child(
                            Button::new(("vol-down", index))
                                .ghost()
                                .small()
                                .label("-")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.adjust_peer_gain(peer_id, -0.25, cx)
                                })),
                        )
                        .child(
                            div()
                                .w(px(36.0))
                                .text_color(cx.theme().muted_foreground)
                                .child(gain_label),
                        )
                        .child(
                            Button::new(("vol-up", index))
                                .ghost()
                                .small()
                                .label("+")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.adjust_peer_gain(peer_id, 0.25, cx)
                                })),
                        )
                        .child(
                            Button::new(("mute-peer", index))
                                .ghost()
                                .small()
                                .label(if muted { "Unmute" } else { "Mute" })
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.toggle_peer_mute(peer_id, cx)
                                })),
                        )
                    })
            })
            .collect();

        let meter_fill_px = (mic_bars as f32 / 20.0) * 100.0;

        div()
            .flex()
            .flex_col()
            .gap_3()
            .child(readout("Session", label, cx))
            .child(readout("Input", input, cx))
            .child(readout("Output", output, cx))
            .child(caption("Participants", cx))
            .child(
                div()
                    .id("participant-list")
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h(px(120.0))
                    .max_h(px(220.0))
                    .overflow_y_scroll()
                    .p_1()
                    .rounded(cx.theme().radius)
                    .border_1()
                    .border_color(cx.theme().border)
                    .children(rows),
            )
            .child(
                div()
                    .id("mic")
                    .flex()
                    .h(px(72.0))
                    .items_center()
                    .justify_center()
                    .rounded(cx.theme().radius_lg)
                    .cursor_pointer()
                    .text_color(gpui::white())
                    .text_lg()
                    .font_weight(FontWeight::SEMIBOLD)
                    .bg(if !has_input {
                        gpui::rgb(0x5A5A5A)
                    } else if recording {
                        gpui::rgb(0xC82020)
                    } else {
                        gpui::rgb(0x3C824A)
                    })
                    .child(if !has_input {
                        "Listen-only (no microphone)"
                    } else if recording {
                        "\u{25CF}  Recording — click to stop"
                    } else {
                        "\u{1F3A4}  Start microphone"
                    })
                    .on_click(cx.listener(|this, _, _, cx| this.toggle_mic(cx))),
            )
            .when(has_input, |parent| {
                parent.child(
                    div()
                        .flex()
                        .gap_2()
                        .items_center()
                        .child(
                            div()
                                .text_color(cx.theme().muted_foreground)
                                .child("Mic level"),
                        )
                        .child(
                            div()
                                .flex_1()
                                .h(px(8.0))
                                .rounded(cx.theme().radius)
                                .bg(cx.theme().muted)
                                .child(
                                    div()
                                        .h_full()
                                        .w(gpui::relative(meter_fill_px / 100.0))
                                        .rounded(cx.theme().radius)
                                        .bg(if recording {
                                            gpui::rgb(0x3C824A)
                                        } else {
                                            gpui::rgb(0x888888)
                                        }),
                                ),
                        ),
                )
            })
            .child(
                div()
                    .text_color(cx.theme().muted_foreground)
                    .child(self.hotkey_hint()),
            )
            .child(
                div()
                    .flex()
                    .gap_2()
                    .child(
                        Button::new("deafen")
                            .label(if deafened { "Undeafen" } else { "Deafen" })
                            .on_click(cx.listener(|this, _, _, cx| this.toggle_deafen(cx))),
                    )
                    .child(
                        div().flex_1().child(
                            Button::new("disconnect")
                                .danger()
                                .label(match hosting {
                                    true => "Stop hosting",
                                    false => "Disconnect",
                                })
                                .on_click(cx.listener(|this, _, _, cx| this.end_session(None, cx))),
                        ),
                    ),
            )
    }
}

fn caption(text: &'static str, cx: &mut Context<RumbleApp>) -> impl IntoElement {
    div().text_color(cx.theme().muted_foreground).child(text)
}

fn field(
    label: &'static str,
    control: impl IntoElement,
    cx: &mut Context<RumbleApp>,
) -> impl IntoElement {
    div()
        .flex()
        .gap_3()
        .items_center()
        .child(
            div()
                .w(px(LABEL_WIDTH))
                .flex_none()
                .text_color(cx.theme().muted_foreground)
                .child(label),
        )
        .child(div().flex_1().child(control))
}

fn readout(label: &'static str, value: String, cx: &mut Context<RumbleApp>) -> impl IntoElement {
    div()
        .flex()
        .gap_3()
        .items_center()
        .child(
            div()
                .w(px(LABEL_WIDTH))
                .flex_none()
                .text_color(cx.theme().muted_foreground)
                .child(label),
        )
        .child(div().flex_1().child(value))
}

#[derive(Clone, Copy)]
enum Modifier {
    Ctrl,
    Alt,
    Shift,
    Meta,
}
