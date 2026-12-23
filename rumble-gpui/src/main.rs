//! GPU-accelerated GUI for rumble, for macOS and Linux.
//!
//! This is a [gpui] front-end — the framework Zed is built on — with widgets from
//! [gpui-component]. It serves every platform except Windows, where `rumble-win`
//! is the GUI and this crate compiles to a stub `main` so the workspace still
//! builds. Run it with `cargo run -p rumble-gpui`.
//!
//! Only the window lives here. Everything it drives — the session pipeline, the
//! device list, the persisted settings — is in `rumble-app`, which `rumble-win`
//! shares, so the two front-ends behave the same without sharing a widget.
//!
//! [gpui]: https://docs.rs/gpui
//! [gpui-component]: https://docs.rs/gpui-component

#[cfg(not(windows))]
mod app;
#[cfg(not(windows))]
mod hotkey;

#[cfg(not(windows))]
fn main() {
    rumble_app::logging::init_gui();
    use gpui::{
        px, size, App, AppContext, Application, Bounds, TitlebarOptions, WindowBounds,
        WindowOptions,
    };
    use gpui_component::Root;

    Application::new().run(|cx: &mut App| {
        // Must happen before any gpui-component widget is built.
        gpui_component::init(cx);

        let bounds = Bounds::centered(None, size(px(420.0), px(680.0)), cx);
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            titlebar: Some(TitlebarOptions {
                title: Some("Rumble".into()),
                ..Default::default()
            }),
            ..Default::default()
        };

        let window = cx.open_window(options, |window, cx| {
            let view = cx.new(|cx| app::RumbleApp::new(window, cx));
            // The first level in the window has to be a Root: it is what renders
            // the layers the dropdowns and dialogs draw into.
            cx.new(|cx| Root::new(view, window, cx))
        });

        if let Err(e) = window {
            eprintln!("failed to open the rumble window: {e:#}");
            cx.quit();
            return;
        }

        // Closing the window should end the process rather than leave it running
        // with nothing on screen.
        cx.on_window_closed(|cx| {
            if cx.windows().is_empty() {
                cx.quit();
            }
        })
        .detach();

        cx.activate(true);

        // Set the Dock / App Switcher icon at runtime so `cargo run -p rumble-gpui`
        // shows the Rumble icon even when launched outside a `.app` bundle.
        #[cfg(target_os = "macos")]
        set_macos_dock_icon();
    });
}

#[cfg(target_os = "macos")]
fn set_macos_dock_icon() {
    use std::ffi::{c_char, c_void};

    const APP_ICON_PNG: &[u8] = include_bytes!("../../packaging/icon.png");

    #[link(name = "AppKit", kind = "framework")]
    #[link(name = "objc")]
    extern "C" {
        fn objc_getClass(name: *const c_char) -> *mut c_void;
        fn sel_registerName(name: *const c_char) -> *mut c_void;
        fn objc_msgSend();
    }

    type MsgSend0 = unsafe extern "C" fn(*mut c_void, *mut c_void) -> *mut c_void;
    type MsgSend1 = unsafe extern "C" fn(*mut c_void, *mut c_void, *mut c_void) -> *mut c_void;
    type MsgSendBytes =
        unsafe extern "C" fn(*mut c_void, *mut c_void, *const u8, usize) -> *mut c_void;
    type MsgSendVoid0 = unsafe extern "C" fn(*mut c_void, *mut c_void);
    type MsgSendVoid1 = unsafe extern "C" fn(*mut c_void, *mut c_void, *mut c_void);

    unsafe {
        // Cast `objc_msgSend` to each exact non-variadic signature (required by the arm64 ABI).
        let msg_send_0: MsgSend0 = std::mem::transmute(objc_msgSend as *const ());
        let msg_send_1: MsgSend1 = std::mem::transmute(objc_msgSend as *const ());
        let msg_send_bytes: MsgSendBytes = std::mem::transmute(objc_msgSend as *const ());
        let msg_send_void_0: MsgSendVoid0 = std::mem::transmute(objc_msgSend as *const ());
        let msg_send_void_1: MsgSendVoid1 = std::mem::transmute(objc_msgSend as *const ());

        let sel_alloc = sel_registerName(c"alloc".as_ptr());
        let sel_release = sel_registerName(c"release".as_ptr());
        let sel_init_bytes = sel_registerName(c"initWithBytes:length:".as_ptr());
        let sel_init_data = sel_registerName(c"initWithData:".as_ptr());
        let sel_shared_app = sel_registerName(c"sharedApplication".as_ptr());
        let sel_set_icon = sel_registerName(c"setApplicationIconImage:".as_ptr());

        let ns_data_cls = objc_getClass(c"NSData".as_ptr());
        let ns_image_cls = objc_getClass(c"NSImage".as_ptr());
        let ns_app_cls = objc_getClass(c"NSApplication".as_ptr());
        if ns_data_cls.is_null() || ns_image_cls.is_null() || ns_app_cls.is_null() {
            return;
        }

        let data_alloc = msg_send_0(ns_data_cls, sel_alloc);
        let data = msg_send_bytes(
            data_alloc,
            sel_init_bytes,
            APP_ICON_PNG.as_ptr(),
            APP_ICON_PNG.len(),
        );
        if data.is_null() {
            return;
        }

        let image_alloc = msg_send_0(ns_image_cls, sel_alloc);
        let image = msg_send_1(image_alloc, sel_init_data, data);
        msg_send_void_0(data, sel_release);
        if image.is_null() {
            return;
        }

        let app = msg_send_0(ns_app_cls, sel_shared_app);
        if !app.is_null() {
            msg_send_void_1(app, sel_set_icon, image);
        }
        msg_send_void_0(image, sel_release);
    }
}

#[cfg(windows)]
fn main() {
    eprintln!("rumble-gpui is the macOS and Linux GUI; on Windows, use rumble-win instead.");
}
