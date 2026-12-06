//! Opt-in performance instrumentation for the v1 release gate (`IDB_PERF`).
//!
//! * `IDB_PERF` unset, empty or `0` — everything below is a single atomic load
//!   (`OnceLock::get`) and returns immediately; no allocation, no I/O.
//! * `IDB_PERF=1` — one line per sample on stderr.
//! * `IDB_PERF=<path>` — the same lines appended to that file (the release
//!   binary has no console on Windows).
//!
//! Line format (tab separated, easy to `Import-Csv -Delimiter "`t"`):
//! `IDB_PERF<TAB><metric><TAB><milliseconds>`.
//!
//! Metrics (all in milliseconds):
//!
//! | metric | meaning |
//! |---|---|
//! | `cold_start_ms` | process entry → first frame painted |
//! | `tables_load_ms` | server-side `load_tables` for the initial schema |
//! | `tables_ui_ms` | applying `TablesLoaded` + rebuilding the schema tree |
//! | `keystroke_to_paint_ms` | text input reaching the editor → end of the next editor paint (software latency; excludes GPU present / display scan-out) |
//! | `autocomplete_ms` | computing the autocomplete popup items |
//! | `first_page_ms` | `execute_query` call → first result page back |
//! | `cancel_ms` | cancel requested in the UI → `QueryCancelled` received |
//! | `editor_paint_ms` | CPU time of one editor paint (no vsync wait) |
//! | `grid_paint_ms` | CPU time of one grid paint |
//! | `grid_frame_interval_ms` | interval between consecutive grid paints while scrolling (`< 100 ms` gaps only) |

use std::io::Write;
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

enum Sink {
    Stderr,
    File(Mutex<std::fs::File>),
}

static SINK: OnceLock<Option<Sink>> = OnceLock::new();

/// How `IDB_PERF` asks for output.
#[derive(Debug, PartialEq, Eq)]
enum Mode {
    Off,
    Stderr,
    File(String),
}

fn parse_mode(value: Option<&str>) -> Mode {
    match value.map(str::trim) {
        None | Some("") | Some("0") => Mode::Off,
        Some("1") => Mode::Stderr,
        Some(path) => Mode::File(path.to_string()),
    }
}

fn init() -> Option<Sink> {
    match parse_mode(std::env::var("IDB_PERF").ok().as_deref()) {
        Mode::Off => None,
        Mode::Stderr => Some(Sink::Stderr),
        Mode::File(path) => std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .map(|f| Sink::File(Mutex::new(f)))
            .ok()
            .or(Some(Sink::Stderr)),
    }
}

fn sink() -> Option<&'static Sink> {
    SINK.get_or_init(init).as_ref()
}

/// `true` when `IDB_PERF` asked for samples.
#[inline]
pub fn enabled() -> bool {
    sink().is_some()
}

fn format_line(metric: &str, ms: f64) -> String {
    format!("IDB_PERF\t{metric}\t{ms:.3}\n")
}

/// Emit one sample. No-op (one atomic load) when disabled.
pub fn record(metric: &str, ms: f64) {
    let Some(sink) = sink() else { return };
    let line = format_line(metric, ms);
    match sink {
        Sink::Stderr => {
            let _ = std::io::stderr().lock().write_all(line.as_bytes());
        }
        Sink::File(file) => {
            if let Ok(mut f) = file.lock() {
                let _ = f.write_all(line.as_bytes());
            }
        }
    }
}

/// Start a stopwatch; `None` (free) when disabled.
#[inline]
pub fn start() -> Option<Instant> {
    enabled().then(Instant::now)
}

/// Record the time since [`start`] under `metric`.
#[inline]
pub fn finish(metric: &str, started: Option<Instant>) {
    if let Some(t) = started {
        record(metric, t.elapsed().as_secs_f64() * 1000.0);
    }
}

// ---- keystroke → paint ------------------------------------------------------

static PENDING_INPUT: Mutex<Option<Instant>> = Mutex::new(None);

/// Text input reached the editor. Only the first input since the last paint
/// counts, so a burst measures its oldest (worst) keystroke.
pub fn mark_input() {
    if !enabled() {
        return;
    }
    if let Ok(mut pending) = PENDING_INPUT.lock()
        && pending.is_none()
    {
        *pending = Some(Instant::now());
    }
}

/// The editor finished painting; closes a pending [`mark_input`].
pub fn editor_painted() {
    if !enabled() {
        return;
    }
    let started = PENDING_INPUT.lock().ok().and_then(|mut p| p.take());
    finish("keystroke_to_paint_ms", started);
}

// ---- grid frames ------------------------------------------------------------

static LAST_GRID_PAINT: Mutex<Option<Instant>> = Mutex::new(None);

/// Longest gap that still counts as "the same scroll gesture".
const SCROLL_GAP_MS: f64 = 100.0;

/// Call at the start of a grid paint; pass the result to [`grid_paint_end`].
pub fn grid_paint_begin() -> Option<Instant> {
    let now = start()?;
    if let Ok(mut last) = LAST_GRID_PAINT.lock() {
        if let Some(prev) = *last {
            let gap = now.duration_since(prev).as_secs_f64() * 1000.0;
            if gap < SCROLL_GAP_MS {
                record("grid_frame_interval_ms", gap);
            }
        }
        *last = Some(now);
    }
    Some(now)
}

pub fn grid_paint_end(started: Option<Instant>) {
    finish("grid_paint_ms", started);
}

/// Drop guard for an editor paint: closes a pending [`mark_input`] when the
/// paint function returns (also on early returns).
pub struct EditorPaintGuard(Option<Instant>);

impl EditorPaintGuard {
    pub fn new() -> Self {
        Self(start())
    }
}

impl Default for EditorPaintGuard {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for EditorPaintGuard {
    fn drop(&mut self) {
        // `editor_paint_ms` is the CPU cost of the paint alone; `keystroke_to_paint_ms` also
        // contains the wait for the next vsync (frames are paced by DwmFlush on Windows).
        finish("editor_paint_ms", self.0.take());
        editor_painted();
    }
}

/// Drop guard for one grid paint (`grid_paint_ms` + frame interval).
pub struct GridPaintGuard(Option<Instant>);

impl GridPaintGuard {
    pub fn new() -> Self {
        Self(grid_paint_begin())
    }
}

impl Default for GridPaintGuard {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for GridPaintGuard {
    fn drop(&mut self) {
        grid_paint_end(self.0.take());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn idb_perf_modes() {
        assert_eq!(parse_mode(None), Mode::Off);
        assert_eq!(parse_mode(Some("")), Mode::Off);
        assert_eq!(parse_mode(Some("0")), Mode::Off);
        assert_eq!(parse_mode(Some("1")), Mode::Stderr);
        assert_eq!(
            parse_mode(Some(" C:\\tmp\\perf.tsv ")),
            Mode::File("C:\\tmp\\perf.tsv".into())
        );
    }

    #[test]
    fn line_format_is_tab_separated_with_three_decimals() {
        assert_eq!(
            format_line("cold_start_ms", 123.4567),
            "IDB_PERF\tcold_start_ms\t123.457\n"
        );
    }
}
