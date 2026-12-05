//! Value Viewer for inspecting JSON/JSONB, long text, NULL, and binary BLOB cells.

use std::fmt::Write as _;

use db_core::storage::{ColumnMeta, format_blob_summary};
use gpui::{
    AnyElement, App, FontWeight, Hsla, InteractiveElement, IntoElement, ParentElement,
    SharedString, StatefulInteractiveElement, Styled, Window, div, hsla, px,
};
use ui_kit::{ButtonVariant, ThemeTokens, button_base, status_pill};

/// Maximum number of BLOB bytes rendered into the hex+ASCII dump to keep UI layout instant.
pub const MAX_HEX_DUMP_BYTES: usize = 4096;

/// Structured representation of an inspected cell value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ValueFormat {
    Null,
    Json {
        pretty: String,
        raw: String,
    },
    LongText {
        text: String,
        line_count: usize,
        char_count: usize,
    },
    Blob {
        byte_len: usize,
        hex_dump: String,
        size_label: String,
    },
}

/// State of the cell Value Viewer side/bottom inspector panel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValueViewerState {
    pub row: usize,
    pub col: usize,
    pub column_name: String,
    pub type_name: String,
    pub format: ValueFormat,
}

impl ValueViewerState {
    /// Inspect a single grid cell and classify/format it as `Null`, `Json`, `LongText`, or `Blob`.
    pub fn inspect(
        row: usize,
        col: usize,
        col_meta: &ColumnMeta,
        full_text: Option<String>,
        raw_bytes: Option<&[u8]>,
    ) -> Self {
        let format = if let Some(bytes) = raw_bytes {
            format_blob_value(bytes)
        } else {
            match full_text {
                None => ValueFormat::Null,
                Some(raw) => classify_text_or_hex_blob(&col_meta.type_name, raw),
            }
        };

        Self {
            row,
            col,
            column_name: col_meta.name.clone(),
            type_name: col_meta.type_name.clone(),
            format,
        }
    }

    /// Compact badge label describing the detected display format.
    pub fn format_badge(&self) -> &'static str {
        match &self.format {
            ValueFormat::Null => "NULL",
            ValueFormat::Json { .. } => "JSON",
            ValueFormat::LongText { .. } => "TEXT",
            ValueFormat::Blob { .. } => "BLOB",
        }
    }

    /// Human-readable metadata summary displayed under the Value Viewer header.
    pub fn metadata_summary(&self) -> String {
        match &self.format {
            ValueFormat::Null => "SQL NULL".to_string(),
            ValueFormat::Json { pretty, raw } => {
                let lines = pretty.lines().count();
                format!("Pretty JSON · {lines} line(s) · {} byte(s) raw", raw.len())
            }
            ValueFormat::LongText {
                line_count,
                char_count,
                ..
            } => format!("{char_count} char(s) · {line_count} line(s)"),
            ValueFormat::Blob {
                byte_len,
                size_label,
                ..
            } => format!("{size_label} · {byte_len} byte(s)"),
        }
    }

    /// Text copied to the clipboard when the user clicks "Copy".
    pub fn copyable_text(&self) -> String {
        match &self.format {
            ValueFormat::Null => "NULL".to_string(),
            ValueFormat::Json { pretty, .. } => pretty.clone(),
            ValueFormat::LongText { text, .. } => text.clone(),
            ValueFormat::Blob { hex_dump, .. } => hex_dump.clone(),
        }
    }
}

fn classify_text_or_hex_blob(type_name: &str, raw: String) -> ValueFormat {
    if is_blob_type(type_name)
        && let Some(decoded) = decode_pg_hex_bytea(&raw)
    {
        return format_blob_value(&decoded);
    }

    let trimmed = raw.trim();
    let looks_like_json_container = (trimmed.starts_with('{') && trimmed.ends_with('}'))
        || (trimmed.starts_with('[') && trimmed.ends_with(']'));

    if (is_json_type(type_name) || looks_like_json_container)
        && let Ok(parsed) = serde_json::from_str::<serde_json::Value>(trimmed)
        && let Ok(pretty) = serde_json::to_string_pretty(&parsed)
    {
        return ValueFormat::Json { pretty, raw };
    }

    let char_count = raw.chars().count();
    let line_count = raw.lines().count();
    ValueFormat::LongText {
        text: raw,
        line_count,
        char_count,
    }
}

fn format_blob_value(bytes: &[u8]) -> ValueFormat {
    let mut size_label = String::new();
    format_blob_summary(bytes.len(), &mut size_label);
    let hex_dump = format_hex_dump(bytes);
    ValueFormat::Blob {
        byte_len: bytes.len(),
        hex_dump,
        size_label,
    }
}

/// Format bytes as a structured 16-byte-per-line hex + ASCII dump.
pub fn format_hex_dump(bytes: &[u8]) -> String {
    if bytes.is_empty() {
        return "(empty binary value)".to_string();
    }

    let shown = &bytes[..bytes.len().min(MAX_HEX_DUMP_BYTES)];
    let mut out = String::with_capacity(shown.len() * 5);

    for (line_idx, chunk) in shown.chunks(16).enumerate() {
        if line_idx > 0 {
            out.push('\n');
        }
        let offset = line_idx * 16;
        let _ = write!(out, "{offset:08x}  ");

        for i in 0..16 {
            if i == 8 {
                out.push(' ');
            }
            if let Some(&b) = chunk.get(i) {
                let _ = write!(out, "{b:02x} ");
            } else {
                out.push_str("   ");
            }
        }

        out.push_str(" |");
        for &b in chunk {
            if b.is_ascii_graphic() || b == b' ' {
                out.push(b as char);
            } else {
                out.push('.');
            }
        }
        out.push('|');
    }

    if bytes.len() > MAX_HEX_DUMP_BYTES {
        let remaining = bytes.len() - MAX_HEX_DUMP_BYTES;
        let _ = write!(out, "\n... ({remaining} more byte(s) truncated)");
    }

    out
}

fn is_json_type(type_name: &str) -> bool {
    let lower = type_name.trim().to_ascii_lowercase();
    lower == "json" || lower == "jsonb"
}

fn is_blob_type(type_name: &str) -> bool {
    let lower = type_name.trim().to_ascii_lowercase();
    matches!(lower.as_str(), "bytea" | "blob" | "binary" | "varbinary")
}

fn decode_pg_hex_bytea(raw: &str) -> Option<Vec<u8>> {
    let hex = raw.strip_prefix("\\x").or_else(|| raw.strip_prefix("\\X"))?;
    let (pairs, remainder) = hex.as_bytes().as_chunks::<2>();
    if !remainder.is_empty() {
        return None;
    }
    let mut out = Vec::with_capacity(pairs.len());
    for pair in pairs {
        let hi = hex_nibble(pair[0])?;
        let lo = hex_nibble(pair[1])?;
        out.push((hi << 4) | lo);
    }
    Some(out)
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn with_alpha(color: Hsla, alpha: f32) -> Hsla {
    hsla(color.h, color.s, color.l, alpha.clamp(0.0, 1.0))
}

fn format_badge_color(format: &ValueFormat, tokens: &ThemeTokens) -> Hsla {
    match format {
        ValueFormat::Null => tokens.text_muted,
        ValueFormat::Json { .. } => tokens.info,
        ValueFormat::LongText { .. } => tokens.success,
        ValueFormat::Blob { .. } => tokens.warning,
    }
}

/// Mouse-first GPUI Value Viewer panel displaying formatted JSON, long text, NULL, or BLOB hex dump.
pub fn render_value_viewer_panel(
    viewer: &ValueViewerState,
    tokens: &ThemeTokens,
    on_copy: impl Fn(String, &mut Window, &mut App) + 'static,
    on_close: impl Fn(&mut Window, &mut App) + 'static,
) -> AnyElement {
    let badge_color = format_badge_color(&viewer.format, tokens);
    let copy_payload = viewer.copyable_text();
    let coords = format!("Row {} · Col {}", viewer.row + 1, viewer.col + 1);
    let type_label = if viewer.type_name.is_empty() {
        "unknown".to_string()
    } else {
        viewer.type_name.clone()
    };

    let body = match &viewer.format {
        ValueFormat::Null => div()
            .flex()
            .flex_col()
            .items_start()
            .gap(px(tokens.spacing_xs))
            .p(px(tokens.spacing_md))
            .child(status_pill("NULL", tokens.text_muted, tokens))
            .child(
                div()
                    .font_family(tokens.font_sans.clone())
                    .text_size(px(tokens.text_sm))
                    .text_color(tokens.text_muted)
                    .child("This cell contains a SQL NULL value."),
            ),
        ValueFormat::Json { pretty, .. } => render_monospace_body(pretty, tokens),
        ValueFormat::LongText { text, .. } => render_monospace_body(text, tokens),
        ValueFormat::Blob {
            hex_dump,
            size_label,
            ..
        } => div()
            .flex()
            .flex_col()
            .gap(px(tokens.spacing_xs))
            .size_full()
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(tokens.spacing_sm))
                    .px(px(tokens.spacing_md))
                    .pt(px(tokens.spacing_sm))
                    .child(status_pill(size_label.clone(), tokens.warning, tokens))
                    .child(
                        div()
                            .font_family(tokens.font_sans.clone())
                            .text_size(px(tokens.text_xs))
                            .text_color(tokens.text_muted)
                            .child("16-byte Hex + ASCII view"),
                    ),
            )
            .child(render_monospace_body(hex_dump, tokens)),
    };

    div()
        .id("value-viewer-panel")
        .flex()
        .flex_col()
        .w_full()
        .h_full()
        .bg(tokens.bg_surface)
        .border_l_1()
        .border_color(tokens.border_subtle)
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(tokens.spacing_sm))
                .h(px(tokens.header_height))
                .px(px(tokens.spacing_md))
                .bg(tokens.bg_surface_elevated)
                .border_b_1()
                .border_color(tokens.border_subtle)
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(tokens.spacing_sm))
                        .min_w_0()
                        .child(
                            div()
                                .px(px(6.0))
                                .py(px(1.0))
                                .rounded(px(tokens.radius_sm))
                                .bg(with_alpha(badge_color, 0.15))
                                .border_1()
                                .border_color(with_alpha(badge_color, 0.35))
                                .font_family(tokens.font_mono.clone())
                                .text_size(px(10.0))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(badge_color)
                                .child(viewer.format_badge()),
                        )
                        .child(
                            div()
                                .font_family(tokens.font_sans.clone())
                                .text_size(px(tokens.text_sm))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(tokens.text_primary)
                                .child(SharedString::from(viewer.column_name.clone())),
                        )
                        .child(
                            div()
                                .font_family(tokens.font_mono.clone())
                                .text_size(px(tokens.text_xs))
                                .text_color(tokens.text_muted)
                                .child(SharedString::from(type_label)),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(tokens.spacing_xs))
                        .child(
                            button_base(
                                "btn-value-viewer-copy",
                                "Copy",
                                ButtonVariant::Secondary,
                                tokens,
                            )
                            .on_click(move |_ev, window, cx| {
                                on_copy(copy_payload.clone(), window, cx);
                            }),
                        )
                        .child(
                            button_base(
                                "btn-value-viewer-close",
                                "Close",
                                ButtonVariant::Ghost,
                                tokens,
                            )
                            .on_click(move |_ev, window, cx| on_close(window, cx)),
                        ),
                ),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .px(px(tokens.spacing_md))
                .py(px(tokens.spacing_xs + 2.0))
                .bg(tokens.bg_surface)
                .border_b_1()
                .border_color(tokens.border_subtle)
                .child(
                    div()
                        .font_family(tokens.font_mono.clone())
                        .text_size(px(tokens.text_xs))
                        .text_color(tokens.text_secondary)
                        .child(SharedString::from(viewer.metadata_summary())),
                )
                .child(
                    div()
                        .font_family(tokens.font_mono.clone())
                        .text_size(px(tokens.text_xs))
                        .text_color(tokens.text_muted)
                        .child(SharedString::from(coords)),
                ),
        )
        .child(div().flex_1().min_h_0().bg(tokens.bg_input).child(body))
        .into_any_element()
}

fn render_monospace_body(content: &str, tokens: &ThemeTokens) -> gpui::Div {
    let mut lines_box = div()
        .id("value-viewer-scroll")
        .flex()
        .flex_col()
        .size_full()
        .p(px(tokens.spacing_md))
        .overflow_y_scroll();

    for line in content.split('\n') {
        lines_box = lines_box.child(
            div()
                .font_family(tokens.font_mono.clone())
                .text_size(px(tokens.text_sm))
                .text_color(tokens.text_primary)
                .child(SharedString::from(if line.is_empty() {
                    " ".to_string()
                } else {
                    line.to_string()
                })),
        );
    }

    div().size_full().child(lines_box)
}

#[cfg(test)]
mod tests {
    use ui_kit::theme;

    use super::*;

    fn meta(name: &str, type_name: &str) -> ColumnMeta {
        ColumnMeta {
            name: name.into(),
            type_name: type_name.into(),
            type_oid: 0,
        }
    }

    #[test]
    fn inspects_json_and_jsonb_pretty_printed() {
        let raw = r#"{"user":"alice","roles":["admin","dba"],"active":true}"#.to_string();
        let viewer = ValueViewerState::inspect(
            3,
            2,
            &meta("payload", "jsonb"),
            Some(raw.clone()),
            None,
        );

        assert_eq!(viewer.format_badge(), "JSON");
        match &viewer.format {
            ValueFormat::Json { pretty, raw: r } => {
                assert_eq!(r, &raw);
                assert!(pretty.contains('\n'));
                assert!(pretty.contains("\"user\": \"alice\""));
                assert!(pretty.contains("\"dba\""));
            }
            other => panic!("expected ValueFormat::Json, got {other:?}"),
        }

        // Also auto-detects valid JSON array stored in a plain text column.
        let text_json = ValueViewerState::inspect(
            0,
            0,
            &meta("tags", "text"),
            Some("[1,2,3]".into()),
            None,
        );
        assert!(matches!(text_json.format, ValueFormat::Json { .. }));
    }

    #[test]
    fn invalid_json_falls_back_cleanly_to_long_text() {
        let invalid = "{not: valid json".to_string();
        let viewer = ValueViewerState::inspect(
            0,
            1,
            &meta("payload", "json"),
            Some(invalid.clone()),
            None,
        );

        assert_eq!(viewer.format_badge(), "TEXT");
        assert_eq!(
            viewer.format,
            ValueFormat::LongText {
                text: invalid.clone(),
                line_count: 1,
                char_count: invalid.chars().count(),
            }
        );
    }

    #[test]
    fn inspects_multiline_long_text_with_stats() {
        let text = "Line one\nLine two\nLine three ✓".to_string();
        let viewer = ValueViewerState::inspect(
            1,
            4,
            &meta("notes", "text"),
            Some(text.clone()),
            None,
        );

        assert_eq!(
            viewer.format,
            ValueFormat::LongText {
                text: text.clone(),
                line_count: 3,
                char_count: text.chars().count(),
            }
        );
        assert!(viewer.metadata_summary().contains("3 line(s)"));
    }

    #[test]
    fn inspects_null_value() {
        let viewer = ValueViewerState::inspect(0, 0, &meta("deleted_at", "timestamptz"), None, None);
        assert_eq!(viewer.format, ValueFormat::Null);
        assert_eq!(viewer.format_badge(), "NULL");
        assert_eq!(viewer.copyable_text(), "NULL");
    }

    #[test]
    fn inspects_blob_with_16_byte_hex_and_ascii_dump() {
        let raw_bytes: Vec<u8> = b"Hello, InvokeDB!\x00\x01\x7f\xff".to_vec();
        let viewer = ValueViewerState::inspect(
            2,
            5,
            &meta("avatar", "bytea"),
            None,
            Some(&raw_bytes),
        );

        assert_eq!(viewer.format_badge(), "BLOB");
        match &viewer.format {
            ValueFormat::Blob {
                byte_len,
                hex_dump,
                size_label,
            } => {
                assert_eq!(*byte_len, 20);
                assert_eq!(size_label, "[BLOB 20 B]");
                let lines: Vec<&str> = hex_dump.lines().collect();
                assert_eq!(lines.len(), 2);
                assert!(lines[0].starts_with("00000000  48 65 6c 6c 6f 2c 20 49  6e 76 6f 6b 65 44 42 21"));
                assert!(lines[0].ends_with("|Hello, InvokeDB!|"));
                assert!(lines[1].starts_with("00000010  00 01 7f ff"));
                assert!(lines[1].ends_with("|....|"));
            }
            other => panic!("expected ValueFormat::Blob, got {other:?}"),
        }

        // Also decodes Postgres `\x...` hex bytea strings when raw_bytes is None.
        let pg_hex = ValueViewerState::inspect(
            0,
            0,
            &meta("payload", "bytea"),
            Some("\\x414243".into()),
            None,
        );
        match pg_hex.format {
            ValueFormat::Blob {
                byte_len,
                ref hex_dump,
                ..
            } => {
                assert_eq!(byte_len, 3);
                assert!(hex_dump.contains("|ABC|"));
            }
            other => panic!("expected Blob from \\x hex string, got {other:?}"),
        }
    }

    #[test]
    fn value_viewer_panel_renders_headlessly_for_all_variants() {
        let tokens = theme();
        let cases = [
            ValueViewerState::inspect(0, 0, &meta("n", "text"), None, None),
            ValueViewerState::inspect(0, 1, &meta("j", "jsonb"), Some("{\"a\":1}".into()), None),
            ValueViewerState::inspect(0, 2, &meta("t", "text"), Some("hello\nworld".into()), None),
            ValueViewerState::inspect(0, 3, &meta("b", "bytea"), None, Some(b"binary")),
        ];

        for viewer in &cases {
            let _el = render_value_viewer_panel(viewer, &tokens, |_, _, _| {}, |_, _| {});
        }
    }
}
