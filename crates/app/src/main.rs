use std::time::Instant;

use gpui::{App, AppContext, Application, Bounds, WindowBounds, WindowOptions, px, size};
use invoke_db_app::app_view::InvokeDbView;

fn main() {
    // Capture process entry time before any GPUI or runtime setup (PRD target: < 300 ms cold start).
    let app_start = Instant::now();
    let app = Application::new().with_assets(ui_kit::EmbeddedAssets);
    ui_kit::perf::record(
        "startup_application_new_ms",
        app_start.elapsed().as_secs_f64() * 1000.0,
    );

    app.run(move |cx: &mut App| {
        ui_kit::perf::record(
            "startup_run_entered_ms",
            app_start.elapsed().as_secs_f64() * 1000.0,
        );
        // Bundled Inter / JetBrains Mono + the theme global, before the first
        // window renders so its first frame already uses the design tokens.
        ui_kit::theme::init(cx);
        ui_kit::perf::record(
            "startup_theme_init_ms",
            app_start.elapsed().as_secs_f64() * 1000.0,
        );
        let bounds = Bounds::centered(None, size(px(1280.0), px(800.0)), cx);
        let _ = cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                ..Default::default()
            },
            move |_window, cx| {
                ui_kit::perf::record(
                    "startup_window_created_ms",
                    app_start.elapsed().as_secs_f64() * 1000.0,
                );
                let view = cx.new(|cx| InvokeDbView::new(app_start, cx));
                ui_kit::perf::record(
                    "startup_view_built_ms",
                    app_start.elapsed().as_secs_f64() * 1000.0,
                );
                view
            },
        );
    });
}
