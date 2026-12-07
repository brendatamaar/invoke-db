//! Popup menus: tree context menus, toolbar dropdowns and the connection picker.

use db_core::schema::ObjectKind;
use gpui::{
    AnyElement, Context, InteractiveElement, IntoElement, MouseButton, ParentElement, Pixels,
    Point, SharedString, StatefulInteractiveElement, Styled, anchored, deferred, div, point, px,
};
use ui_kit::{Icon, IconName};

use crate::schema_tree::{NodeTarget, parse_node_id};

use super::InvokeDbView;
use super::commands::UiCommand;
use super::table_tab::TableSection;

pub(super) enum MenuEntry {
    Header(SharedString),
    Separator,
    Item {
        label: SharedString,
        icon: IconName,
        shortcut: Option<&'static str>,
        danger: bool,
        command: UiCommand,
    },
}

pub(super) struct MenuState {
    position: Point<Pixels>,
    entries: Vec<MenuEntry>,
}

pub(super) fn item(
    label: impl Into<SharedString>,
    icon: IconName,
    command: UiCommand,
) -> MenuEntry {
    MenuEntry::Item {
        label: label.into(),
        icon,
        shortcut: None,
        danger: false,
        command,
    }
}

pub(super) fn item_key(
    label: impl Into<SharedString>,
    icon: IconName,
    shortcut: &'static str,
    command: UiCommand,
) -> MenuEntry {
    MenuEntry::Item {
        label: label.into(),
        icon,
        shortcut: Some(shortcut),
        danger: false,
        command,
    }
}

impl InvokeDbView {
    pub(super) fn open_menu(
        &mut self,
        position: Point<Pixels>,
        entries: Vec<MenuEntry>,
        cx: &mut Context<Self>,
    ) {
        if entries.is_empty() {
            return;
        }
        self.menu = Some(MenuState {
            // Just below and right of the pointer, so the click that opened the
            // menu cannot also pick an entry.
            position: point(position.x + px(2.0), position.y + px(8.0)),
            entries,
        });
        cx.notify();
    }

    pub(super) fn connection_menu(&self, profile_id: &str) -> Vec<MenuEntry> {
        let Some(rt) = self.profiles.iter().find(|p| p.profile.id == profile_id) else {
            return Vec::new();
        };
        let id = profile_id.to_string();
        let connected = rt.is_connected() || rt.connecting;
        let mut entries = vec![if connected {
            item(
                "Disconnect",
                IconName::Unplug,
                UiCommand::Disconnect(id.clone()),
            )
        } else {
            item("Connect", IconName::Plug, UiCommand::Connect(id.clone()))
        }];
        entries.push(item_key(
            "New query",
            IconName::Code,
            "Alt N",
            UiCommand::NewQuery {
                profile_id: Some(id.clone()),
            },
        ));
        if rt.is_connected() {
            entries.extend([
                item(
                    "Refresh",
                    IconName::Refresh,
                    UiCommand::RefreshConnection(id.clone()),
                ),
                item(
                    "Monitor sessions",
                    IconName::Monitor,
                    UiCommand::Monitor {
                        profile_id: Some(id.clone()),
                    },
                ),
                item(
                    "Backup / restore…",
                    IconName::Backup,
                    UiCommand::Backup {
                        profile_id: Some(id.clone()),
                    },
                ),
            ]);
        }
        entries.extend([
            MenuEntry::Separator,
            item(
                "Edit connection…",
                IconName::Edit,
                UiCommand::EditConnection(id.clone()),
            ),
            item(
                "Duplicate",
                IconName::Copy,
                UiCommand::DuplicateConnection(id.clone()),
            ),
            MenuEntry::Separator,
            MenuEntry::Item {
                label: "Delete connection".into(),
                icon: IconName::Trash,
                shortcut: None,
                danger: true,
                command: UiCommand::ConfirmDelete(id),
            },
        ]);
        entries
    }

    /// Menu of a schema-tree row below a connection.
    pub(super) fn node_menu(&self, profile_id: &str, node_id: &str) -> Vec<MenuEntry> {
        let pid = profile_id.to_string();
        let new_query = item(
            "New query",
            IconName::Code,
            UiCommand::NewQuery {
                profile_id: Some(pid.clone()),
            },
        );
        match parse_node_id(node_id) {
            Some(NodeTarget::Database { .. }) => vec![
                new_query,
                item(
                    "Refresh",
                    IconName::Refresh,
                    UiCommand::RefreshConnection(pid.clone()),
                ),
                item(
                    "Backup / restore…",
                    IconName::Backup,
                    UiCommand::Backup {
                        profile_id: Some(pid),
                    },
                ),
            ],
            Some(NodeTarget::Schema { schema, .. } | NodeTarget::Folder { schema, .. }) => vec![
                new_query,
                item(
                    "View ER diagram",
                    IconName::Diagram,
                    UiCommand::ErDiagram {
                        profile_id: Some(pid.clone()),
                        schema: Some(schema.clone()),
                    },
                ),
                item("Compare schemas…", IconName::Diff, UiCommand::SchemaDiff),
                MenuEntry::Separator,
                item(
                    "Refresh",
                    IconName::Refresh,
                    UiCommand::RefreshSchema {
                        profile_id: pid,
                        schema,
                    },
                ),
            ],
            Some(NodeTarget::Object { schema, name, kind }) => {
                self.object_menu(&pid, &schema, &name, kind)
            }
            Some(NodeTarget::Column { column, .. }) => {
                vec![item("Copy name", IconName::Copy, UiCommand::Copy(column))]
            }
            None => Vec::new(),
        }
    }

    fn object_menu(
        &self,
        profile_id: &str,
        schema: &str,
        name: &str,
        kind: ObjectKind,
    ) -> Vec<MenuEntry> {
        let open = |section| UiCommand::OpenObject {
            profile_id: profile_id.to_string(),
            schema: schema.to_string(),
            name: name.to_string(),
            kind,
            section,
        };
        let copy = item(
            "Copy name",
            IconName::Copy,
            UiCommand::Copy(format!("{schema}.{name}")),
        );
        if matches!(kind, ObjectKind::Function | ObjectKind::Procedure) {
            return vec![
                item("View DDL", IconName::Code, open(TableSection::Ddl)),
                copy,
            ];
        }
        let mut entries = vec![
            item_key(
                "Open data",
                IconName::Table,
                "Double-click",
                open(TableSection::Data),
            ),
            item(
                "Select top 200",
                IconName::Play,
                UiCommand::SelectTop {
                    profile_id: profile_id.to_string(),
                    schema: schema.to_string(),
                    name: name.to_string(),
                },
            ),
            item(
                "View columns",
                IconName::Format,
                open(TableSection::Columns),
            ),
            item("View DDL", IconName::Code, open(TableSection::Ddl)),
            item(
                "ER diagram",
                IconName::Diagram,
                UiCommand::ErDiagram {
                    profile_id: Some(profile_id.to_string()),
                    schema: Some(schema.to_string()),
                },
            ),
            MenuEntry::Separator,
            item(
                "Export data…",
                IconName::Export,
                UiCommand::ExportTable {
                    profile_id: profile_id.to_string(),
                    schema: schema.to_string(),
                    table: name.to_string(),
                },
            ),
        ];
        if kind == ObjectKind::Table {
            entries.push(item(
                "Import data…",
                IconName::Import,
                UiCommand::ImportTable {
                    profile_id: profile_id.to_string(),
                    schema: schema.to_string(),
                    table: name.to_string(),
                },
            ));
        }
        entries.push(copy);
        entries
    }

    /// Connection choices for the active query tab.
    pub(super) fn connection_picker_menu(&self) -> Vec<MenuEntry> {
        let bound = self
            .editor_tabs
            .get(self.active_editor_tab)
            .and_then(|t| t.core.profile_id.as_deref());
        let mut entries = vec![MenuEntry::Header("Run this tab on".into())];
        for rt in &self.profiles {
            let label = if rt.is_connected() {
                rt.profile.name.clone()
            } else {
                format!("{}  (connect)", rt.profile.name)
            };
            let icon = if bound == Some(rt.profile.id.as_str()) {
                IconName::Check
            } else {
                IconName::Database
            };
            entries.push(item(label, icon, UiCommand::BindTab(rt.profile.id.clone())));
        }
        if self.profiles.is_empty() {
            entries.push(item(
                "New connection…",
                IconName::Plus,
                UiCommand::NewConnection,
            ));
        }
        entries
    }

    pub(super) fn run_menu(&self) -> Vec<MenuEntry> {
        vec![
            item_key("Run statement", IconName::Play, "Ctrl ↵", UiCommand::Run),
            item("Run selection", IconName::Play, UiCommand::RunSelection),
            item_key("Run script", IconName::PlayAll, "Alt X", UiCommand::RunAll),
            MenuEntry::Separator,
            item_key(
                "Explain plan",
                IconName::Explain,
                "Ctrl E",
                UiCommand::Explain,
            ),
        ]
    }

    pub(super) fn query_more_menu(&self) -> Vec<MenuEntry> {
        vec![
            item_key(
                "Open file…",
                IconName::FolderOpen,
                "Ctrl O",
                UiCommand::OpenFile,
            ),
            item_key("Save", IconName::Save, "Ctrl S", UiCommand::SaveFile),
            MenuEntry::Separator,
            item("Duplicate tab", IconName::Copy, UiCommand::DuplicateTab),
        ]
    }

    pub(super) fn app_menu(&self) -> Vec<MenuEntry> {
        vec![
            item("New connection…", IconName::Plus, UiCommand::NewConnection),
            item("Compare schemas…", IconName::Diff, UiCommand::SchemaDiff),
            item(
                "Monitor sessions",
                IconName::Monitor,
                UiCommand::Monitor { profile_id: None },
            ),
            item(
                "ER diagram",
                IconName::Diagram,
                UiCommand::ErDiagram {
                    profile_id: None,
                    schema: None,
                },
            ),
            item(
                "Backup / restore…",
                IconName::Backup,
                UiCommand::Backup { profile_id: None },
            ),
            MenuEntry::Separator,
            item_key(
                "Search and shortcuts",
                IconName::Search,
                "Ctrl K",
                UiCommand::OpenPalette,
            ),
        ]
    }

    pub(super) fn render_menu(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let menu = self.menu.as_ref()?;
        let t = &self.tokens;
        let mut panel = div()
            .id("popup-menu")
            .occlude()
            .flex()
            .flex_col()
            .min_w(px(210.0))
            .max_h(px(420.0))
            .overflow_y_scroll()
            .p(px(4.0))
            .rounded(px(8.0))
            .bg(t.bg_surface_elevated)
            .border_1()
            .border_color(t.border_default)
            .shadow_lg()
            .font_family(t.font_sans.clone())
            .text_size(px(t.text_sm));

        for (index, entry) in menu.entries.iter().enumerate() {
            panel = match entry {
                MenuEntry::Header(label) => panel.child(
                    div()
                        .px(px(8.0))
                        .pt(px(6.0))
                        .pb(px(2.0))
                        .text_size(px(t.text_xs))
                        .text_color(t.text_muted)
                        .child(label.clone()),
                ),
                MenuEntry::Separator => panel.child(
                    div()
                        .flex_none()
                        .h(px(1.0))
                        .mx(px(2.0))
                        .my(px(4.0))
                        .bg(t.border_default),
                ),
                MenuEntry::Item {
                    label,
                    icon,
                    shortcut,
                    danger,
                    command,
                } => {
                    let command = command.clone();
                    let color = if *danger { t.danger } else { t.text_secondary };
                    let hover_bg = t.bg_selected;
                    let hover_fg = if *danger { t.danger } else { t.text_primary };
                    panel.child(
                        div()
                            .id(("menu-item", index))
                            .flex()
                            .flex_none()
                            .flex_row()
                            .items_center()
                            .gap(px(8.0))
                            .h(px(28.0))
                            .px(px(8.0))
                            .rounded(px(t.radius_sm))
                            .text_color(color)
                            .cursor_pointer()
                            .hover(move |s| s.bg(hover_bg).text_color(hover_fg))
                            .child(Icon::new(*icon, color).small())
                            .child(div().flex_1().min_w_0().truncate().child(label.clone()))
                            .children(shortcut.map(|s| {
                                div()
                                    .pl(px(16.0))
                                    .text_size(px(t.text_xs))
                                    .text_color(t.text_muted)
                                    .child(s)
                            }))
                            .on_click(cx.listener(move |this, _ev, window, cx| {
                                this.run_command(command.clone(), window, cx);
                            })),
                    )
                }
            };
        }

        let close = cx.listener(|this, _ev: &gpui::MouseDownEvent, _window, cx| {
            this.menu = None;
            this.focus_editor = true;
            cx.notify();
        });
        let close_right = cx.listener(|this, _ev: &gpui::MouseDownEvent, _window, cx| {
            this.menu = None;
            cx.notify();
        });
        Some(
            div()
                .absolute()
                .inset_0()
                .child(
                    div()
                        .absolute()
                        .inset_0()
                        .occlude()
                        .on_mouse_down(MouseButton::Left, close)
                        .on_mouse_down(MouseButton::Right, close_right),
                )
                .child(
                    deferred(
                        anchored()
                            .position(menu.position)
                            .snap_to_window_with_margin(px(6.0))
                            .child(panel),
                    )
                    .with_priority(1),
                )
                .into_any_element(),
        )
    }
}
