#![windows_subsystem = "windows"]

use std::path::PathBuf;

use gpui::{AppContext, Bounds, TaskExt, WindowBounds, WindowOptions, px, size};
use gpui_component::{Root, Theme, TitleBar};
use pdf_search::{
    app::{self, PdfSearch},
    extract, state,
};

fn main() {
    extract::run_if_worker();
    let folder = std::env::args_os()
        .nth(1)
        .and_then(|arg| std::path::absolute(PathBuf::from(arg)).ok())
        .filter(|path| path.is_dir())
        .or_else(state::last_folder);
    gpui_platform::application().with_assets(gpui_kit_assets::Assets).run(move |cx| {
        gpui_component::init(cx);
        app::bind_keys(cx);
        cx.on_window_closed(|cx, _| {
            if cx.windows().is_empty() {
                cx.quit();
            }
        })
        .detach();
        let bounds = Bounds::centered(None, size(px(1400.), px(900.)), cx);
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            app_id: Some("pdf-search".into()),
            window_min_size: Some(size(px(760.), px(480.))),
            ..TitleBar::window_options()
        };
        cx.open_window(options, |window, cx| {
            window.set_window_title("PDF Search");
            Theme::sync_system_appearance(Some(window), cx);
            let view = cx.new(|cx| PdfSearch::new(folder, window, cx));
            cx.new(|cx| Root::new(view, window, cx))
        })
        .detach_and_log_err(cx);
    });
}
