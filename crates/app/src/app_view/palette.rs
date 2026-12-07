//! Ctrl+K command palette: jump to objects, run actions, switch connections
//! and reopen past queries.

use db_core::schema::ObjectKind;
use gpui::{
    AnyElement, Context, InteractiveElement, IntoElement, KeyDownEvent, MouseButton, ParentElement,
    StatefulInteractiveElement, Styled, Window, div, hsla, px,
};
use ui_kit::{Icon, IconName, kbd_hint};

use super::commands::UiCommand;
use super::table_tab::TableSection;
use super::{InvokeDbView, typed_text};

/// Rows shown per group for a non-empty search.
const GROUP_LIMIT: usize = 40;
/// Objects listed before anything is typed.
const IDLE_OBJECTS: usize = 6;
const RECENT_LIMIT: usize = 5;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PaletteGroup {
    Actions,
    Connections,
    Objects,
    Recent,
}

impl PaletteGroup {
    const fn label(self) -> &'static str {
        match self {
            Self::Actions => "Actions",
            Self::Connections => "Connections",
            Self::Objects => "Tables, views and functions",
            Self::Recent => "Recent queries",
        }
    }
}

pub(super) struct PaletteItem {
    group: PaletteGroup,
    label: String,
    detail: String,
    icon: IconName,
    shortcut: Option<&'static str>,
    command: UiCommand,
}

pub(super) struct PaletteState {
    query: String,
    items: Vec<PaletteItem>,
    /// Indexes into `items`, in display order.
    visible: Vec<usize>,
    selected: usize,
}

impl PaletteState {
    fn new(items: Vec<PaletteItem>) -> Self {
        let visible = rank(&items, "");
        Self {
            query: String::new(),
            items,
            visible,
            selected: 0,
        }
    }

    fn refresh(&mut self) {
        self.visible = rank(&self.items, &self.query);
        self.selected = 0;
    }

    /// Child index of the selected row in the list, which also holds headers.
    fn selected_child(&self) -> usize {
        let mut headers = 0;
        let mut previous = None;
        for &index in self.visible.iter().take(self.selected + 1) {
            let group = self.items[index].group;
            if previous != Some(group) {
                headers += 1;
                previous = Some(group);
            }
        }
        self.selected + headers
    }
}

/// Higher is better; `None` means no match. A substring beats a subsequence,
/// and an earlier substring beats a later one.
fn score(needle: &str, text: &str) -> Option<u32> {
    if needle.is_empty() {
        return Some(1);
    }
    let text = text.to_ascii_lowercase();
    if let Some(at) = text.find(needle) {
        return Some(1000 - u32::try_from(at.min(900)).unwrap_or(900));
    }
    let mut wanted = needle.chars();
    let mut next = wanted.next();
    for ch in text.chars() {
        if Some(ch) == next {
            next = wanted.next();
        }
    }
    next.is_none().then_some(10)
}

/// Display order of `items` for `query`.
fn rank(items: &[PaletteItem], query: &str) -> Vec<usize> {
    let needle = query.trim().to_ascii_lowercase();
    if needle.is_empty() {
        let of = |group: PaletteGroup| {
            items
                .iter()
                .enumerate()
                .filter(move |(_, item)| item.group == group)
                .map(|(index, _)| index)
        };
        return of(PaletteGroup::Actions)
            .chain(of(PaletteGroup::Connections))
            .chain(of(PaletteGroup::Recent))
            .chain(of(PaletteGroup::Objects).take(IDLE_OBJECTS))
            .collect();
    }

    let mut out = Vec::new();
    for group in [
        PaletteGroup::Objects,
        PaletteGroup::Actions,
        PaletteGroup::Connections,
        PaletteGroup::Recent,
    ] {
        let mut matches: Vec<(u32, usize, usize)> = items
            .iter()
            .enumerate()
            .filter(|(_, item)| item.group == group)
            .filter_map(|(index, item)| {
                let label = score(&needle, &item.label);
                // The detail (connection, schema) counts for less than the name.
                let detail = score(&needle, &item.detail).map(|s| s / 4);
                let best = label.max(detail)?;
                Some((best, item.label.len(), index))
            })
            .collect();
        matches.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)).then(a.2.cmp(&b.2)));
        out.extend(matches.into_iter().take(GROUP_LIMIT).map(|m| m.2));
    }
    out
}

fn action(
    label: impl Into<String>,
    icon: IconName,
    shortcut: Option<&'static str>,
    command: UiCommand,
) -> PaletteItem {
    PaletteItem {
        group: PaletteGroup::Actions,
        label: label.into(),
        detail: String::new(),
        icon,
        shortcut,
        command,
    }
}

impl InvokeDbView {
    pub(super) fn open_palette(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.menu = None;
        self.palette = Some(PaletteState::new(self.palette_items()));
        self.palette_scroll.scroll_to_item(0);
        window.focus(&self.focus_handle);
        cx.notify();
    }

    fn palette_items(&self) -> Vec<PaletteItem> {
        let mut items = vec![action(
            "New query",
            IconName::Code,
            Some("Alt N"),
            UiCommand::NewQuery { profile_id: None },
        )];
        if self.active_is_query() {
            items.extend([
                action(
                    "Run statement",
                    IconName::Play,
                    Some("Ctrl ↵"),
                    UiCommand::Run,
                ),
                action(
                    "Run script",
                    IconName::PlayAll,
                    Some("Alt X"),
                    UiCommand::RunAll,
                ),
                action(
                    "Explain plan",
                    IconName::Explain,
                    Some("Ctrl E"),
                    UiCommand::Explain,
                ),
                action(
                    "Format SQL",
                    IconName::Format,
                    Some("Shift Alt F"),
                    UiCommand::Format,
                ),
                action(
                    "Save file",
                    IconName::Save,
                    Some("Ctrl S"),
                    UiCommand::SaveFile,
                ),
            ]);
        }
        items.extend([
            action(
                "Open file…",
                IconName::FolderOpen,
                Some("Ctrl O"),
                UiCommand::OpenFile,
            ),
            action(
                "New connection…",
                IconName::Plus,
                None,
                UiCommand::NewConnection,
            ),
            action(
                "ER diagram",
                IconName::Diagram,
                None,
                UiCommand::ErDiagram {
                    profile_id: None,
                    schema: None,
                },
            ),
            action(
                "Compare schemas…",
                IconName::Diff,
                None,
                UiCommand::SchemaDiff,
            ),
            action(
                "Monitor sessions",
                IconName::Monitor,
                None,
                UiCommand::Monitor { profile_id: None },
            ),
            action(
                "Backup / restore…",
                IconName::Backup,
                None,
                UiCommand::Backup { profile_id: None },
            ),
            action(
                "Query history",
                IconName::History,
                None,
                UiCommand::ToggleHistory,
            ),
            action(
                "Toggle sidebar",
                IconName::Sidebar,
                Some("Ctrl B"),
                UiCommand::ToggleSidebar,
            ),
        ]);

        for rt in &self.profiles {
            let connected = rt.is_connected();
            items.push(PaletteItem {
                group: PaletteGroup::Connections,
                label: rt.profile.name.clone(),
                detail: if connected {
                    "Connected · new query".into()
                } else {
                    "Connect".into()
                },
                icon: IconName::Database,
                shortcut: None,
                command: if connected {
                    UiCommand::NewQuery {
                        profile_id: Some(rt.profile.id.clone()),
                    }
                } else {
                    UiCommand::Connect(rt.profile.id.clone())
                },
            });
        }

        for rt in self.profiles.iter().filter(|rt| rt.is_connected()) {
            let cache = &rt.schema_cache;
            let object = |schema: &str, name: &str, kind: ObjectKind, icon: IconName| PaletteItem {
                group: PaletteGroup::Objects,
                label: name.to_string(),
                detail: format!("{} · {schema}", rt.profile.name),
                icon,
                shortcut: None,
                command: UiCommand::OpenObject {
                    profile_id: rt.profile.id.clone(),
                    schema: schema.to_string(),
                    name: name.to_string(),
                    kind,
                    section: if matches!(kind, ObjectKind::Function | ObjectKind::Procedure) {
                        TableSection::Ddl
                    } else {
                        TableSection::Data
                    },
                },
            };
            for db in cache.list_databases() {
                for schema in cache.list_schemas(&db.name) {
                    let name = schema.name.as_str();
                    items.extend(
                        cache
                            .list_tables(name)
                            .into_iter()
                            .map(|t| object(name, &t.name, t.kind, IconName::Table)),
                    );
                    items.extend(
                        cache
                            .list_views(name)
                            .into_iter()
                            .map(|t| object(name, &t.name, t.kind, IconName::Eye)),
                    );
                    items.extend(
                        cache.list_functions(name).into_iter().map(|f| {
                            object(name, &f.name, ObjectKind::Function, IconName::Function)
                        }),
                    );
                }
            }
        }

        let mut recent: Vec<_> = self.query_history.entries().iter().collect();
        recent.sort_by_key(|entry| std::cmp::Reverse(entry.executed_at_epoch_ms));
        items.extend(
            recent
                .into_iter()
                .filter_map(|entry| {
                    let rt = self
                        .profiles
                        .iter()
                        .find(|p| p.profile.id == entry.profile_id)?;
                    Some(PaletteItem {
                        group: PaletteGroup::Recent,
                        label: entry
                            .sql
                            .split_whitespace()
                            .collect::<Vec<_>>()
                            .join(" ")
                            .chars()
                            .take(70)
                            .collect(),
                        detail: rt.profile.name.clone(),
                        icon: IconName::History,
                        shortcut: None,
                        command: UiCommand::OpenSql {
                            profile_id: entry.profile_id.clone(),
                            sql: entry.sql.clone(),
                        },
                    })
                })
                .take(RECENT_LIMIT),
        );
        items
    }

    fn choose_palette_row(&mut self, row: usize, window: &mut Window, cx: &mut Context<Self>) {
        let command = self.palette.as_ref().and_then(|p| {
            p.visible
                .get(row)
                .map(|&index| p.items[index].command.clone())
        });
        if let Some(command) = command {
            self.run_command(command, window, cx);
        }
    }

    pub(super) fn handle_palette_key(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let key = event.keystroke.key.as_str();
        let mods = &event.keystroke.modifiers;
        let primary = mods.control || mods.platform;
        let Some(palette) = self.palette.as_mut() else {
            return;
        };
        match key {
            "escape" => {
                self.palette = None;
                self.focus_editor = true;
            }
            "k" if primary => {
                self.palette = None;
                self.focus_editor = true;
            }
            "enter" => {
                let row = palette.selected;
                self.choose_palette_row(row, window, cx);
                return;
            }
            "up" => {
                palette.selected = palette.selected.saturating_sub(1);
                self.palette_scroll.scroll_to_item(palette.selected_child());
            }
            "down" => {
                if palette.selected + 1 < palette.visible.len() {
                    palette.selected += 1;
                }
                self.palette_scroll.scroll_to_item(palette.selected_child());
            }
            "backspace" => {
                palette.query.pop();
                palette.refresh();
                self.palette_scroll.scroll_to_item(0);
            }
            "v" if primary => {
                if let Some(text) = cx.read_from_clipboard().and_then(|c| c.text()) {
                    palette
                        .query
                        .extend(text.chars().filter(|c| !c.is_control()));
                    palette.refresh();
                }
            }
            _ => {
                if !primary
                    && !mods.alt
                    && let Some(text) = typed_text(&event.keystroke)
                    && text.chars().any(|c| !c.is_control())
                {
                    palette
                        .query
                        .extend(text.chars().filter(|c| !c.is_control()));
                    palette.refresh();
                    self.palette_scroll.scroll_to_item(0);
                }
            }
        }
        cx.notify();
    }

    pub(super) fn render_palette(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let palette = self.palette.as_ref()?;
        let t = &self.tokens;

        let mut list = div()
            .id("palette-list")
            .flex()
            .flex_col()
            .max_h(px(340.0))
            .overflow_y_scroll()
            .track_scroll(&self.palette_scroll)
            .p(px(6.0));
        let mut previous = None;
        for (row, &index) in palette.visible.iter().enumerate() {
            let entry = &palette.items[index];
            if previous != Some(entry.group) {
                previous = Some(entry.group);
                list = list.child(
                    div()
                        .flex_none()
                        .px(px(8.0))
                        .pt(px(8.0))
                        .pb(px(4.0))
                        .text_size(px(t.text_xs))
                        .text_color(t.text_muted)
                        .child(entry.group.label()),
                );
            }
            let selected = row == palette.selected;
            let trailing = if entry.detail.is_empty() {
                entry.shortcut.map(|s| kbd_hint(s, t).into_any_element())
            } else {
                Some(
                    div()
                        .flex_none()
                        .text_size(px(t.text_sm))
                        .text_color(t.text_muted)
                        .child(entry.detail.clone())
                        .into_any_element(),
                )
            };
            list = list.child(
                div()
                    .id(("palette-row", row))
                    .flex()
                    .flex_none()
                    .flex_row()
                    .items_center()
                    .gap(px(10.0))
                    .h(px(34.0))
                    .px(px(10.0))
                    .rounded(px(t.radius_sm))
                    .cursor_pointer()
                    .text_color(if selected {
                        t.text_primary
                    } else {
                        t.text_secondary
                    })
                    .when(selected, |d| d.bg(t.bg_selected))
                    .child(Icon::new(entry.icon, t.text_muted).size(14.0))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .child(entry.label.clone()),
                    )
                    .children(trailing)
                    .on_mouse_move(cx.listener(move |this, _ev, _window, cx| {
                        if let Some(palette) = this.palette.as_mut()
                            && palette.selected != row
                        {
                            palette.selected = row;
                            cx.notify();
                        }
                    }))
                    .on_click(cx.listener(move |this, _ev, window, cx| {
                        this.choose_palette_row(row, window, cx);
                    })),
            );
        }
        if palette.visible.is_empty() {
            list = list.child(
                div()
                    .p(px(24.0))
                    .text_color(t.text_muted)
                    .child(format!("No results for “{}”", palette.query)),
            );
        }

        let query = if palette.query.is_empty() {
            div()
                .flex()
                .flex_row()
                .items_center()
                .child(div().w(px(1.5)).h(px(16.0)).bg(t.border_focus))
                .child(
                    div()
                        .text_color(t.text_muted)
                        .child("Search tables, actions, connections…"),
                )
        } else {
            div()
                .flex()
                .flex_row()
                .items_center()
                .child(palette.query.clone())
                .child(div().w(px(1.5)).h(px(16.0)).bg(t.border_focus))
        };

        let panel = div()
            .occlude()
            .flex()
            .flex_col()
            .w(px(560.0))
            .rounded(px(10.0))
            .overflow_hidden()
            .bg(t.bg_surface_elevated)
            .border_1()
            .border_color(t.border_default)
            .shadow_lg()
            .font_family(t.font_sans.clone())
            .text_size(px(t.text_md))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .h(px(46.0))
                    .px(px(14.0))
                    .border_b_1()
                    .border_color(t.border_default)
                    .child(Icon::new(IconName::Search, t.text_muted).size(15.0))
                    .child(query),
            )
            .child(list)
            .child(
                div()
                    .flex()
                    .flex_row()
                    .gap(px(14.0))
                    .px(px(14.0))
                    .py(px(8.0))
                    .border_t_1()
                    .border_color(t.border_default)
                    .text_size(px(t.text_xs))
                    .text_color(t.text_muted)
                    .child("↑↓ navigate")
                    .child("↵ open")
                    .child("Esc close"),
            );

        Some(
            div()
                .absolute()
                .inset_0()
                .child(
                    div()
                        .absolute()
                        .inset_0()
                        .occlude()
                        .bg(hsla(0.0, 0.0, 0.0, 0.45))
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _ev, _window, cx| {
                                this.palette = None;
                                this.focus_editor = true;
                                cx.notify();
                            }),
                        ),
                )
                .child(
                    div()
                        .absolute()
                        .top(px(70.0))
                        .left_0()
                        .right_0()
                        .flex()
                        .justify_center()
                        .child(panel),
                )
                .into_any_element(),
        )
    }
}

use super::FluentWhen as _;

#[cfg(test)]
mod tests {
    use super::*;

    fn item(group: PaletteGroup, label: &str, detail: &str) -> PaletteItem {
        PaletteItem {
            group,
            label: label.into(),
            detail: detail.into(),
            icon: IconName::Code,
            shortcut: None,
            command: UiCommand::ToggleSidebar,
        }
    }

    fn labels(items: &[PaletteItem], query: &str) -> Vec<String> {
        rank(items, query)
            .into_iter()
            .map(|i| items[i].label.clone())
            .collect()
    }

    #[test]
    fn substring_beats_subsequence_and_earlier_beats_later() {
        assert!(score("bal", "balance") > score("bal", "history_balance"));
        assert!(score("bal", "history_balance") > score("bal", "b_a_l"));
        assert_eq!(score("bal", "company"), None);
        assert_eq!(score("lab", "balance"), None);
    }

    #[test]
    fn empty_query_lists_actions_first_and_only_a_few_objects() {
        let mut items: Vec<PaletteItem> = (0..20)
            .map(|i| item(PaletteGroup::Objects, &format!("t{i}"), "db · public"))
            .collect();
        items.push(item(PaletteGroup::Recent, "select 1", "db"));
        items.push(item(PaletteGroup::Actions, "New query", ""));
        let shown = labels(&items, "  ");
        assert_eq!(shown.len(), 2 + IDLE_OBJECTS);
        assert_eq!(&shown[..2], ["New query", "select 1"]);
    }

    #[test]
    fn search_puts_objects_first_and_matches_names_over_details() {
        let items = vec![
            item(PaletteGroup::Actions, "Format SQL", ""),
            item(PaletteGroup::Objects, "orders", "crm · public"),
            item(PaletteGroup::Objects, "crm_users", "shop · public"),
            item(PaletteGroup::Connections, "crm", "Connect"),
        ];
        assert_eq!(labels(&items, "crm"), ["crm_users", "orders", "crm"]);
        assert!(labels(&items, "zzz").is_empty());
    }

    #[test]
    fn selected_child_counts_group_headers() {
        let mut state = PaletteState::new(vec![
            item(PaletteGroup::Actions, "a", ""),
            item(PaletteGroup::Actions, "b", ""),
            item(PaletteGroup::Connections, "c", ""),
        ]);
        assert_eq!(state.selected_child(), 1);
        state.selected = 2;
        assert_eq!(state.selected_child(), 4);
    }
}
