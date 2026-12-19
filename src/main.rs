mod ads;
mod assets;
mod auth;
mod backend;
mod client_install;
mod client_setup;
mod config;
mod pool;
mod proxy;
mod text_input;
mod ui;

use gpui::prelude::*;
use gpui::{
    App, Bounds, KeyBinding, Menu, MenuItem, QuitMode, TitlebarOptions, WindowBounds,
    WindowOptions, actions, px, size,
};
use gpui_platform::application;
use std::sync::Arc;

actions!(freepi_router, [Quit]);

#[cfg(target_os = "macos")]
const QUIT_KEY: &str = "cmd-q";
#[cfg(not(target_os = "macos"))]
const QUIT_KEY: &str = "ctrl-q";

#[cfg(target_os = "macos")]
fn set_macos_dock_icon() {
    use objc2::AnyThread;
    use objc2_app_kit::{NSApplication, NSImage};
    use objc2_foundation::{MainThreadMarker, NSData};

    const ICON_BYTES: &[u8] = include_bytes!("../assets/app-icon.png");
    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    let data = NSData::with_bytes(ICON_BYTES);
    let Some(image) = NSImage::initWithData(NSImage::alloc(), &data) else {
        return;
    };
    let app = NSApplication::sharedApplication(mtm);
    unsafe { app.setApplicationIconImage(Some(&image)) };
}

fn main() {
    let backend = Arc::new(backend::Backend::start());

    application()
        .with_assets(assets::Assets)
        .with_quit_mode(QuitMode::LastWindowClosed)
        .run(move |cx: &mut App| {
            #[cfg(target_os = "macos")]
            set_macos_dock_icon();
            cx.set_menus([Menu::new("Freepi Router").items([MenuItem::action("Quit", Quit)])]);
            cx.bind_keys([KeyBinding::new(QUIT_KEY, Quit, None)]);
            cx.on_action(|_: &Quit, cx| cx.quit());
            text_input::init(cx);

            let bounds = Bounds::centered(None, size(px(800.), px(540.)), cx);
            let window_backend = backend.clone();
            cx.open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(bounds)),
                    window_min_size: Some(size(px(640.), px(420.))),
                    titlebar: Some(TitlebarOptions {
                        title: Some("Freepi Router".into()),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                move |window, cx| {
                    window.set_window_title("Freepi Router");
                    let backend_for_view = window_backend.clone();
                    let view = cx.new(|cx| ui::RouterView::new(cx, backend_for_view));
                    let visibility_backend = window_backend.clone();
                    let subscription = window.observe_window_visibility(move |visibility, _, _| {
                        visibility_backend
                            .send(backend::Command::SetVisible(visibility.is_visible()));
                    });
                    view.update(cx, |view, _| {
                        view.set_visibility_subscription(subscription);
                    });
                    // GPUI can report Hidden during window creation even though
                    // the window is about to be shown. Treat the window as
                    // visible once created; later occlusion changes still come
                    // through observe_window_visibility and pause/resume ads.
                    window_backend.send(backend::Command::SetVisible(true));
                    view
                },
            )
            .detach_and_log_err(cx);
            cx.activate(true);
        });
}
