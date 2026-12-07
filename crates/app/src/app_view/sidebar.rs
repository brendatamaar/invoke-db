//! The sidebar: one tree of connections, each holding its database objects.

use std::collections::HashSet;
use std::path::Path;

use db_core::connection::ProfileState;
use db_core::schema::ObjectKind;
use gpui::{
    AnyElement, App, Context, Entity, InteractiveElement, IntoElement, MouseButton, ParentElement,
    SharedString, StatefulInteractiveElement, Styled, Window, div, px,
};
use ui_kit::{
    ButtonVariant, Icon, IconName, NodeStatus, TreeAction, TreeNode, TreeNodeKind,
    VirtualTreeElement, button_with_icon, icon_button, tooltip,
};

use crate::profiles::{ConnectionProfile, ProfileRuntimeState};
use crate::runtime::RuntimeCommand;
use crate::schema_tree::{NodeTarget, build_schema_tree, parse_node_id};

use super::table_tab::TableSection;
use super::{ActiveField, FluentWhen as _, InvokeDbView};

/// Separates the connection id from the schema-tree node id.
const SCOPE: char = '\u{1e}';

pub(super) fn scoped_node_id(profile_id: &str, inner: &str) -> SharedString {
    SharedString::from(format!("{profile_id}{SCOPE}{inner}"))
}

/// `(connection id, node below it)`; the second is `None` for the connection row.
pub(super) fn split_node_id(id: &str) -> Option<(&str, Option<&str>)> {
    let (profile_id, inner) = id.split_once(SCOPE)?;
    Some((profile_id, (!inner.is_empty()).then_some(inner)))
}

fn connection_status(rt: &ProfileRuntimeState) -> NodeStatus {
    if rt.connecting || rt.core.profile_state == ProfileState::Closing {
        NodeStatus::Busy
    } else if rt.is_connected() {
        NodeStatus::On
    } else if rt.last_error.is_some() || rt.core.profile_state == ProfileState::Dropped {
        NodeStatus::Error
    } else {
        NodeStatus::Off
    }
}

/// Where the connection points, short enough for a tree row.
fn connection_detail(profile: &ConnectionProfile) -> String {
    match (&profile.config.endpoint, &profile.config.file_path) {
        (Some(endpoint), _) => endpoint.host.clone(),
        (None, Some(path)) => Path::new(path)
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or(path)
            .to_string(),
        (None, None) => profile.config.database.clone(),
    }
}

/// Flatten every connection and, for connected ones, its objects.
///
/// While filtering, a connection stays only if it or one of its objects matches.
pub(super) fn build_connection_tree(
    profiles: &[ProfileRuntimeState],
    filter: &str,
    collapsed: &HashSet<String>,
) -> Vec<TreeNode> {
    let needle = filter.trim().to_ascii_lowercase();
    let filtering = !needle.is_empty();
    let mut out = Vec::new();
    for rt in profiles {
        let id = rt.profile.id.as_str();
        let connected = rt.is_connected() && !rt.connecting;
        let expanded = connected && (filtering || !collapsed.contains(id));
        let children = if expanded {
            build_schema_tree(rt, filter)
        } else {
            Vec::new()
        };
        if filtering
            && children.is_empty()
            && !rt.profile.name.to_ascii_lowercase().contains(&needle)
        {
            continue;
        }
        out.push(TreeNode {
            id: scoped_node_id(id, ""),
            label: SharedString::from(rt.profile.name.clone()),
            detail: Some(SharedString::from(connection_detail(&rt.profile))),
            kind: TreeNodeKind::Connection,
            depth: 0,
            expandable: connected,
            expanded,
            loading: false,
            status: Some(connection_status(rt)),
        });
        out.extend(children.into_iter().map(|node| TreeNode {
            id: scoped_node_id(id, &node.id),
            depth: node.depth + 1,
            ..node
        }));
    }
    out
}

impl InvokeDbView {
    pub(super) fn rebuild_schema_tree(&mut self, cx: &mut Context<Self>) {
        let nodes = build_connection_tree(
            &self.profiles,
            &self.schema_filter,
            &self.collapsed_connections,
        );
        let needle = self.schema_filter.clone();
        self.tree_state.update(cx, |state, cx| {
            state.set_highlight(&needle);
            state.set_nodes(nodes);
            cx.notify();
        });
    }

    /// Click on a connection row: connect it, or fold / unfold it.
    fn toggle_connection(&mut self, profile_id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(rt) = self.profiles.iter().find(|p| p.profile.id == profile_id) else {
            return;
        };
        if rt.connecting {
            return;
        }
        if rt.is_connected() {
            if !self.collapsed_connections.remove(profile_id) {
                self.collapsed_connections.insert(profile_id.to_string());
            }
        } else {
            self.collapsed_connections.remove(profile_id);
            self.request_connect_profile(profile_id, window, cx);
        }
        self.rebuild_schema_tree(cx);
    }

    fn toggle_schema_node(&mut self, profile_id: &str, node_id: &str, cx: &mut Context<Self>) {
        let node_id = SharedString::from(node_id.to_string());
        let mut load = None;
        if let Some(rt) = self.profile_mut(profile_id) {
            let now_expanded = !rt.expanded_nodes.remove(&node_id);
            if now_expanded {
                rt.expanded_nodes.insert(node_id.clone());
            }
            if now_expanded
                && let Some(NodeTarget::Schema { schema, .. }) = parse_node_id(&node_id)
                && !rt.loaded_schemas.contains(&schema)
                && !rt.loading_schemas.contains(&schema)
            {
                rt.loading_schemas.insert(schema.clone());
                load = Some(schema);
            }
        }
        if let Some(schema) = load {
            let _ = self.runtime.try_send(RuntimeCommand::LoadSchemaTables {
                profile_id: profile_id.to_string(),
                schema,
            });
        }
        self.rebuild_schema_tree(cx);
    }

    pub(super) fn handle_tree_action(
        &mut self,
        action: TreeAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (id, position) = match &action {
            TreeAction::Select(id) | TreeAction::ToggleExpand(id) | TreeAction::Activate(id) => {
                (id.clone(), None)
            }
            TreeAction::ContextMenu { id, position } => (id.clone(), Some(*position)),
        };
        let Some((profile_id, inner)) = split_node_id(&id) else {
            return;
        };
        self.active_field = ActiveField::None;
        if inner.is_some() || matches!(action, TreeAction::Select(_)) {
            self.active_profile_id = Some(profile_id.to_string());
            self.auto_bind_active_tab_if_needed(profile_id);
        }

        if let Some(position) = position {
            let entries = match inner {
                Some(node) => self.node_menu(profile_id, node),
                None => self.connection_menu(profile_id),
            };
            self.open_menu(position, entries, cx);
            return;
        }

        match (inner, action) {
            (None, TreeAction::Select(_) | TreeAction::ToggleExpand(_)) => {
                self.toggle_connection(profile_id, window, cx);
            }
            (Some(node), TreeAction::ToggleExpand(_)) => {
                self.toggle_schema_node(profile_id, node, cx);
            }
            (Some(node), TreeAction::Select(_)) => {
                if matches!(
                    parse_node_id(node),
                    Some(
                        NodeTarget::Database { .. }
                            | NodeTarget::Schema { .. }
                            | NodeTarget::Folder { .. }
                    )
                ) {
                    self.toggle_schema_node(profile_id, node, cx);
                }
            }
            (Some(node), TreeAction::Activate(_)) => {
                if let Some(NodeTarget::Object { schema, name, kind }) = parse_node_id(node) {
                    let section = if matches!(kind, ObjectKind::Function | ObjectKind::Procedure) {
                        TableSection::Ddl
                    } else {
                        TableSection::Data
                    };
                    self.open_object(profile_id, &schema, &name, kind, section, cx);
                }
            }
            _ => {}
        }
        cx.notify();
    }

    fn render_filter_box(&self, cx: &mut Context<Self>) -> AnyElement {
        let t = &self.tokens;
        let focused = self.active_field == ActiveField::SchemaFilter;
        let empty = self.schema_filter.is_empty();
        let selected = focused && self.field_all_selected && !empty;
        let caret = || div().flex_none().w(px(1.5)).h(px(12.0)).bg(t.border_focus);

        let mut text = div()
            .id("schema-filter-input")
            .flex()
            .flex_row()
            .items_center()
            .flex_1()
            .min_w_0()
            .overflow_hidden()
            .cursor_text()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _ev, window, cx| {
                    this.active_field = ActiveField::SchemaFilter;
                    this.field_all_selected = false;
                    window.focus(&this.focus_handle);
                    cx.notify();
                }),
            );
        text = if empty {
            text.when(focused, |row| row.child(caret())).child(
                div()
                    .min_w_0()
                    .truncate()
                    .text_color(t.text_muted)
                    .child("Filter objects…"),
            )
        } else {
            text.child(
                div()
                    .min_w_0()
                    .truncate()
                    .text_color(t.text_primary)
                    .when(selected, |d| d.bg(t.bg_selected))
                    .child(self.schema_filter.clone()),
            )
            .when(focused && !selected, |row| row.child(caret()))
        };

        div()
            .px(px(8.0))
            .pt(px(8.0))
            .pb(px(6.0))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.0))
                    .h(px(26.0))
                    .px(px(8.0))
                    .rounded(px(t.radius_sm))
                    .bg(t.bg_app)
                    .border_1()
                    .border_color(if focused {
                        t.border_focus
                    } else {
                        t.border_subtle
                    })
                    .text_size(px(t.text_sm))
                    .child(Icon::new(IconName::Search, t.text_muted).size(13.0))
                    .child(text)
                    .when(!empty, |row| {
                        row.child(
                            icon_button(
                                "btn-clear-filter",
                                IconName::Close,
                                ButtonVariant::Ghost,
                                t,
                            )
                            .size(px(18.0))
                            .on_click(cx.listener(
                                |this, _ev, _window, cx| {
                                    this.schema_filter.clear();
                                    this.rebuild_schema_tree(cx);
                                    cx.notify();
                                },
                            )),
                        )
                    }),
            )
            .into_any_element()
    }

    pub(super) fn render_sidebar(&self, cx: &mut Context<Self>) -> AnyElement {
        let t = &self.tokens;
        let view: Entity<Self> = cx.entity().clone();

        let header = div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .pl(px(14.0))
            .pr(px(8.0))
            .pb(px(2.0))
            .child(
                div()
                    .text_size(px(t.text_xs))
                    .text_color(t.text_muted)
                    .child("Connections"),
            )
            .child(
                icon_button(
                    "btn-new-connection",
                    IconName::Plus,
                    ButtonVariant::Ghost,
                    t,
                )
                .size(px(20.0))
                .tooltip(tooltip("New connection"))
                .on_click(cx.listener(|this, _ev, window, cx| {
                    this.open_new_profile_form(window, cx);
                })),
            );

        let body = if self.profiles.is_empty() {
            div()
                .flex()
                .flex_col()
                .gap(px(8.0))
                .px(px(14.0))
                .pt(px(8.0))
                .child(
                    div()
                        .text_size(px(t.text_sm))
                        .text_color(t.text_muted)
                        .child("No connections yet."),
                )
                .child(
                    button_with_icon(
                        "btn-empty-new-connection",
                        IconName::Plus,
                        "New connection",
                        ButtonVariant::Secondary,
                        t,
                    )
                    .on_click(cx.listener(|this, _ev, window, cx| {
                        this.open_new_profile_form(window, cx);
                    })),
                )
                .into_any_element()
        } else if self.tree_state.read(cx).is_empty() && !self.schema_filter.is_empty() {
            div()
                .px(px(14.0))
                .pt(px(12.0))
                .text_size(px(t.text_sm))
                .text_color(t.text_muted)
                .child(format!("No objects match “{}”", self.schema_filter))
                .into_any_element()
        } else {
            VirtualTreeElement::new(
                "schema-virtual-tree",
                self.tree_state.clone(),
                move |action, window, cx: &mut App| {
                    view.update(cx, |this, cx| this.handle_tree_action(action, window, cx));
                },
            )
            .into_any_element()
        };

        div()
            .flex()
            .flex_col()
            .flex_none()
            .w(px(t.sidebar_width))
            .h_full()
            .bg(t.bg_sidebar)
            .border_r_1()
            .border_color(t.border_subtle)
            .child(self.render_filter_box(cx))
            .child(header)
            .child(div().flex_1().min_h(px(0.0)).w_full().child(body))
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use db_core::driver::SslMode;

    use crate::profiles::PasswordPolicy;

    fn profile(id: &str, name: &str) -> ProfileRuntimeState {
        let mut rt = ProfileRuntimeState::new(ConnectionProfile::new_postgres(
            id,
            name,
            "db.internal",
            5432,
            "app",
            "app",
            SslMode::Prefer,
            PasswordPolicy::Save,
        ));
        let _ = rt.on_app_start();
        rt
    }

    #[test]
    fn node_ids_keep_the_connection_and_the_inner_node_apart() {
        let inner = "obj\u{1f}public\u{1f}table\u{1f}users";
        let id = scoped_node_id("p1", inner);
        assert_eq!(split_node_id(&id), Some(("p1", Some(inner))));
        assert_eq!(split_node_id(&scoped_node_id("p1", "")), Some(("p1", None)));
        assert_eq!(split_node_id("p1"), None);
    }

    #[test]
    fn disconnected_connections_are_single_rows_showing_the_host() {
        let profiles = [profile("a", "crm_dev"), profile("b", "shop_prod")];
        let nodes = build_connection_tree(&profiles, "", &HashSet::new());
        assert_eq!(nodes.len(), 2);
        assert_eq!(nodes[0].detail, Some("db.internal".into()));
        assert_eq!(nodes[0].status, Some(NodeStatus::Off));
        assert!(!nodes[0].expandable);
    }

    #[test]
    fn filter_keeps_only_connections_that_match_by_name() {
        let profiles = [profile("a", "crm_dev"), profile("b", "shop_prod")];
        let nodes = build_connection_tree(&profiles, "SHOP", &HashSet::new());
        let labels: Vec<&str> = nodes.iter().map(|n| n.label.as_ref()).collect();
        assert_eq!(labels, ["shop_prod"]);
    }
}
