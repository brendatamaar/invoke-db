use std::time::Instant;

use gpui::{App, AppContext, Application, Bounds, WindowBounds, WindowOptions, px, size};
use invoke_db_app::app_view::InvokeDbView;

fn main() {
    // Capture process entry time before any GPUI or runtime setup (PRD target: < 300 ms cold start).
    let app_start = Instant::now();

    Application::new().run(move |cx: &mut App| {
        let bounds = Bounds::centered(None, size(px(1280.0), px(800.0)), cx);
        let _ = cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                ..Default::default()
            },
            move |_window, cx| cx.new(|cx| InvokeDbView::new(app_start, cx)),
        );
    });
}
