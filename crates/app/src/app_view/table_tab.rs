//! Object tab of one table, view or function: Data, Columns and DDL.

use db_core::driver::DbEngine;
use db_core::schema::{ObjectKind, TablePrivileges};
use db_sql::quote_ident;
use gpui::{
    AnyElement, Context, FontWeight, InteractiveElement, IntoElement, MouseButton, MouseDownEvent,
    ParentElement, StatefulInteractiveElement, Styled, div, px,
};
use ui_kit::{
    ButtonVariant, ICON_SIZE_SM, Icon, IconName, TextStyleExt, button_with_icon, icon_button,
    input_shell, tooltip,
};

use crate::editor_tab::RunScope;
use crate::param_ui::dialect_for_engine;
use crate::runtime::RuntimeCommand;
use crate::schema_tree::object_node_id;

use super::commands::UiCommand;
use super::menu::item;
use super::sidebar::scoped_node_id;
use super::workspace::{TabKind, row_count_label};
use super::{ActiveField, CARET_WIDTH, FluentWhen as _, InvokeDbView};

/// The Data / Columns / DDL section bar.
const SECTION_BAR_HEIGHT: f32 = 32.0;
/// The WHERE filter of a table tab.
const FILTER_WIDTH: f32 = 380.0;
/// Line-number gutter of the DDL view.
const DDL_GUTTER_WIDTH: f32 = 44.0;

/// Rows fetched by the Data view and by "Select top".
pub(super) const TABLE_PAGE_LIMIT: usize = 200;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum TableSection {
    Data,
    Columns,
    Ddl,
}

pub(super) struct TableTab {
    pub schema: String,
    pub name: String,
    pub kind: ObjectKind,
    pub section: TableSection,
    /// `WHERE` condition typed above the data grid.
    pub filter: String,
    pub ddl: Option<String>,
    pub ddl_loading: bool,
    pub ddl_error: Option<String>,
}

impl TableTab {
    fn is_routine(&self) -> bool {
        matches!(self.kind, ObjectKind::Function | ObjectKind::Procedure)
    }
}

/// `SELECT *` of one table with an optional condition.
///
/// The condition may not smuggle in a second statement: a filter box must never
/// run anything but this one `SELECT`.
pub(super) fn table_data_query(
    engine: DbEngine,
    schema: &str,
    table: &str,
    filter: &str,
    limit: usize,
) -> Result<String, String> {
    let dialect = dialect_for_engine(engine);
    let quote = |name: &str| quote_ident(dialect, name).map_err(|e| e.to_string());
    let target = if schema.is_empty() {
        quote(table)?
    } else {
        format!("{}.{}", quote(schema)?, quote(table)?)
    };
    let condition = filter.trim().trim_end_matches(';').trim_end();
    let condition = if condition.is_empty() {
        String::new()
    } else {
        format!("\nWHERE {condition}")
    };
    let sql = format!("SELECT *\nFROM {target}{condition}\nLIMIT {limit};");
    if db_sql::executable_statements(&sql).len() != 1 {
        return Err("The filter must be a single condition, without ';'".into());
    }
    Ok(sql)
}

impl InvokeDbView {
    fn table_tab(&self, tab_id: u64) -> Option<&TableTab> {
        match self.tab_kinds.get(&tab_id) {
            Some(TabKind::Table(table)) => Some(table),
            _ => None,
        }
    }

    pub(super) fn table_tab_mut(&mut self, tab_id: u64) -> Option<&mut TableTab> {
        match self.tab_kinds.get_mut(&tab_id) {
            Some(TabKind::Table(table)) => Some(table),
            _ => None,
        }
    }

    /// Open (or focus) the tab of one object.
    pub(super) fn open_object(
        &mut self,
        profile_id: &str,
        schema: &str,
        name: &str,
        kind: ObjectKind,
        section: TableSection,
        cx: &mut Context<Self>,
    ) {
        let existing = self.editor_tabs.iter().position(|tab| {
            tab.core.profile_id.as_deref() == Some(profile_id)
                && self
                    .table_tab(tab.core.id.0)
                    .is_some_and(|t| t.schema == schema && t.name == name && t.kind == kind)
        });
        let tab_id = match existing {
            Some(index) => {
                self.activate_tab(index);
                self.editor_tabs[index].core.id.0
            }
            None => self.push_tab(
                name.to_string(),
                Some(profile_id.to_string()),
                Some(TabKind::Table(TableTab {
                    schema: schema.to_string(),
                    name: name.to_string(),
                    kind,
                    section,
                    filter: String::new(),
                    ddl: None,
                    ddl_loading: false,
                    ddl_error: None,
                })),
                cx,
            ),
        };
        let selected = scoped_node_id(profile_id, &object_node_id(schema, kind, name));
        self.tree_state.update(cx, |state, cx| {
            state.set_selected(Some(selected));
            cx.notify();
        });
        // A tab that is already open keeps its rows; a new one loads them.
        let load_rows = section == TableSection::Data
            && self
                .editor_tabs
                .get(self.active_editor_tab)
                .is_some_and(|t| t.core.result_tabs.is_empty());
        self.show_table_section(tab_id, section, load_rows, cx);
    }

    fn show_table_section(
        &mut self,
        tab_id: u64,
        section: TableSection,
        load_rows: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(table) = self.table_tab_mut(tab_id) else {
            return;
        };
        table.section = section;
        let needs_ddl = section == TableSection::Ddl && table.ddl.is_none() && !table.ddl_loading;
        if self.active_field == ActiveField::TableFilter {
            self.active_field = ActiveField::None;
        }
        if needs_ddl {
            self.load_ddl(tab_id);
        }
        if load_rows {
            self.load_table_data(tab_id, cx);
        }
        cx.notify();
    }

    /// Run the Data view's query in the (active) table tab.
    pub(super) fn load_table_data(&mut self, tab_id: u64, cx: &mut Context<Self>) {
        let Some(index) = self.tab_index(tab_id) else {
            return;
        };
        if index != self.active_editor_tab {
            return;
        }
        let pending = self
            .tab_extras
            .get(&tab_id)
            .and_then(|e| e.grid_panel.edit.as_ref())
            .map_or(0, |ctrl| ctrl.pending_count());
        if pending > 0 {
            self.notice = format!("Cannot reload: commit or roll back {pending} edit(s) first");
            return;
        }
        let profile_id = self.editor_tabs[index].core.profile_id.clone();
        let Some(rt) = profile_id
            .as_deref()
            .and_then(|pid| self.profiles.iter().find(|p| p.profile.id == pid))
        else {
            return;
        };
        if !rt.is_connected() {
            self.notice = format!("Cannot load: connect '{}' first", rt.profile.name);
            return;
        }
        let engine = rt.profile.config.engine;
        let Some(table) = self.table_tab(tab_id) else {
            return;
        };
        match table_data_query(
            engine,
            &table.schema,
            &table.name,
            &table.filter,
            TABLE_PAGE_LIMIT,
        ) {
            Ok(sql) => {
                self.editor_tabs[index].editor.update(cx, |editor, cx| {
                    editor.load_text(&sql);
                    cx.notify();
                });
                self.run_active_editor(RunScope::All, cx);
            }
            Err(error) => self.notice = error,
        }
    }

    fn load_ddl(&mut self, tab_id: u64) {
        let Some(profile_id) = self
            .tab_index(tab_id)
            .and_then(|i| self.editor_tabs[i].core.profile_id.clone())
        else {
            return;
        };
        let Some(table) = self.table_tab_mut(tab_id) else {
            return;
        };
        table.ddl_loading = true;
        table.ddl_error = None;
        let command = RuntimeCommand::LoadDdl {
            profile_id,
            schema: table.schema.clone(),
            object_name: table.name.clone(),
            kind: table.kind,
        };
        let _ = self.runtime.try_send(command);
    }

    /// Deliver a DDL answer to every tab showing that object.
    pub(super) fn apply_ddl(
        &mut self,
        profile_id: &str,
        schema: &str,
        name: &str,
        result: Result<String, String>,
    ) {
        let ids: Vec<u64> = self
            .editor_tabs
            .iter()
            .filter(|t| t.core.profile_id.as_deref() == Some(profile_id))
            .map(|t| t.core.id.0)
            .collect();
        for id in ids {
            if let Some(table) = self.table_tab_mut(id)
                && table.schema == schema
                && table.name == name
            {
                table.ddl_loading = false;
                match &result {
                    Ok(ddl) => table.ddl = Some(ddl.clone()),
                    Err(error) => table.ddl_error = Some(error.clone()),
                }
            }
        }
    }

    // =========================================================================
    // Rendering
    // =========================================================================

    pub(super) fn render_table_tab(
        &self,
        tab_id: u64,
        table: &TableTab,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let t = &self.tokens;
        let profile_name = self
            .editor_tabs
            .get(self.active_editor_tab)
            .and_then(|tab| tab.core.profile_id.as_deref())
            .and_then(|pid| self.profiles.iter().find(|p| p.profile.id == pid))
            .map_or("disconnected", |rt| rt.profile.name.as_str());

        let sections: &[(TableSection, &str)] = if table.is_routine() {
            &[(TableSection::Ddl, "DDL")]
        } else {
            &[
                (TableSection::Data, "Data"),
                (TableSection::Columns, "Columns"),
                (TableSection::Ddl, "DDL"),
            ]
        };
        let mut header = div()
            .flex()
            .flex_none()
            .flex_row()
            .items_center()
            .gap(px(t.spacing_lg))
            .h(px(SECTION_BAR_HEIGHT))
            .w_full()
            .px(px(t.spacing_md))
            .bg(t.bg_panel)
            .border_b_1()
            .border_color(t.line)
            .text_style(&::tokens::TEXT_SMALL, t);
        for (index, &(section, label)) in sections.iter().enumerate() {
            let active = section == table.section;
            let hover_fg = t.ink;
            header = header.child(
                div()
                    .id(("table-section", index))
                    .flex()
                    .flex_none()
                    .items_center()
                    .h_full()
                    .border_b_2()
                    .border_color(if active {
                        t.accent
                    } else {
                        gpui::transparent_black()
                    })
                    .when(active, |d| d.font_weight(FontWeight::MEDIUM))
                    .text_color(if active { t.ink } else { t.ink_muted })
                    .cursor_pointer()
                    .when(!active, |d| d.hover(move |s| s.text_color(hover_fg)))
                    .child(label)
                    .on_click(cx.listener(move |this, _ev, _window, cx| {
                        let load_rows = section == TableSection::Data
                            && this
                                .editor_tabs
                                .get(this.active_editor_tab)
                                .is_some_and(|t| t.core.result_tabs.is_empty());
                        this.show_table_section(tab_id, section, load_rows, cx);
                    })),
            );
        }
        header = header.child(
            div()
                .ml_auto()
                .flex()
                .items_center()
                .min_w_0()
                .truncate()
                .text_style(&::tokens::TEXT_CODE_SMALL, t)
                .text_color(t.ink_faint)
                .child(format!("{profile_name} · {}.{}", table.schema, table.name)),
        );

        let body = match table.section {
            TableSection::Data => self.render_table_data(tab_id, table, cx),
            TableSection::Columns => self.render_table_columns(table),
            TableSection::Ddl => self.render_table_ddl(tab_id, table, cx),
        };

        div()
            .flex()
            .flex_col()
            .size_full()
            .child(header)
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h(px(0.0))
                    .w_full()
                    .child(body),
            )
            .into_any_element()
    }

    fn render_table_data(
        &self,
        tab_id: u64,
        table: &TableTab,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let t = &self.tokens;
        let tab = &self.editor_tabs[self.active_editor_tab];
        let profile_id = tab.core.profile_id.clone().unwrap_or_default();
        let focused = self.active_field == ActiveField::TableFilter;
        let caret = || {
            div()
                .flex_none()
                .w(px(CARET_WIDTH))
                .h(px(ICON_SIZE_SM))
                .bg(t.focus)
        };

        let mut input = input_shell(focused, t)
            .id("table-filter")
            .w(px(FILTER_WIDTH))
            .overflow_hidden()
            .cursor_text()
            .text_style(&::tokens::TEXT_CODE, t)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _ev, window, cx| {
                    this.active_field = ActiveField::TableFilter;
                    this.field_all_selected = false;
                    window.focus(&this.focus_handle);
                    cx.notify();
                }),
            )
            .child(Icon::muted(IconName::Filter, t).small());
        input = if table.filter.is_empty() {
            input.when(focused, |row| row.child(caret())).child(
                div()
                    .text_color(t.ink_faint)
                    .child("WHERE …  (Enter to apply)"),
            )
        } else {
            input
                .child(
                    div()
                        .min_w_0()
                        .truncate()
                        .when(focused && self.field_all_selected, |d| {
                            d.bg(t.accent_soft).rounded(px(t.radius_sm))
                        })
                        .child(table.filter.clone()),
                )
                .when(focused, |row| row.child(caret()))
        };

        let schema = table.schema.clone();
        let name = table.name.clone();
        let kind = table.kind;
        let rows = tab
            .core
            .active_result()
            .map(|r| row_count_label(r.table.row_count()))
            .unwrap_or_default();
        let sql = tab.editor.read(cx).text();
        let sql_profile = profile_id.clone();

        let export = UiCommand::ExportTable {
            profile_id: profile_id.clone(),
            schema: schema.clone(),
            table: name.clone(),
        };
        let bar = div()
            .flex()
            .flex_none()
            .flex_row()
            .items_center()
            .gap(px(t.spacing_xs))
            .h(px(t.toolbar_height))
            .w_full()
            .px(px(t.spacing_md))
            .bg(t.bg_panel)
            .border_b_1()
            .border_color(t.line)
            .child(div().mr(px(t.spacing_xs)).child(input))
            .child(
                icon_button("table-refresh", IconName::Refresh, ButtonVariant::Ghost, t)
                    .tooltip(tooltip("Reload"))
                    .on_click(cx.listener(move |this, _ev, _window, cx| {
                        this.load_table_data(tab_id, cx);
                        cx.notify();
                    })),
            )
            .child(
                icon_button("table-open-sql", IconName::Code, ButtonVariant::Ghost, t)
                    .tooltip(tooltip("Open in SQL editor"))
                    .on_click(cx.listener(move |this, _ev, window, cx| {
                        let command = UiCommand::OpenSql {
                            profile_id: sql_profile.clone(),
                            sql: sql.clone(),
                        };
                        this.run_command(command, window, cx);
                    })),
            )
            .child(
                div()
                    .ml_auto()
                    .flex_none()
                    .mr(px(t.spacing_sm))
                    .text_style(&::tokens::TEXT_SMALL, t)
                    .text_color(t.ink_faint)
                    .child(rows),
            )
            .child(
                button_with_icon(
                    "table-export",
                    IconName::Export,
                    "Export",
                    ButtonVariant::Secondary,
                    t,
                )
                .tooltip(tooltip("Export the whole table"))
                .on_click(cx.listener(move |this, _ev, window, cx| {
                    this.run_command(export.clone(), window, cx);
                })),
            )
            .child(
                icon_button("table-more", IconName::More, ButtonVariant::Ghost, t)
                    .tooltip(tooltip("More"))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, ev: &MouseDownEvent, _window, cx| {
                            let mut entries = Vec::new();
                            if kind == ObjectKind::Table {
                                entries.push(item(
                                    "Import data…",
                                    IconName::Import,
                                    UiCommand::ImportTable {
                                        profile_id: profile_id.clone(),
                                        schema: schema.clone(),
                                        table: name.clone(),
                                    },
                                ));
                            }
                            entries.push(item(
                                "ER diagram",
                                IconName::Diagram,
                                UiCommand::ErDiagram {
                                    profile_id: Some(profile_id.clone()),
                                    schema: Some(schema.clone()),
                                },
                            ));
                            entries.push(item(
                                "Copy name",
                                IconName::Copy,
                                UiCommand::Copy(format!("{schema}.{name}")),
                            ));
                            this.open_menu(ev.position, entries, cx);
                        }),
                    ),
            );

        let body = match tab.core.active_result() {
            Some(result) => self.render_result_body(tab_id, result, cx),
            None => div()
                .p(px(t.spacing_md))
                .text_style(&::tokens::TEXT_SMALL, t)
                .text_color(t.ink_faint)
                .child("No rows loaded. Press Reload.")
                .into_any_element(),
        };

        div()
            .flex()
            .flex_col()
            .size_full()
            .child(bar)
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h(px(0.0))
                    .w_full()
                    .child(body),
            )
            .into_any_element()
    }

    fn render_table_columns(&self, table: &TableTab) -> AnyElement {
        let t = &self.tokens;
        let info = self
            .editor_tabs
            .get(self.active_editor_tab)
            .and_then(|tab| tab.core.profile_id.as_deref())
            .and_then(|pid| self.profiles.iter().find(|p| p.profile.id == pid))
            .and_then(|rt| rt.schema_cache.get_table(&table.schema, &table.name));
        let Some(info) = info else {
            return div()
                .p(px(t.spacing_md))
                .text_style(&::tokens::TEXT_SMALL, t)
                .text_color(t.ink_faint)
                .child("Column details are not loaded for this object.")
                .into_any_element();
        };

        let cell = |width: f32| {
            div()
                .flex_none()
                .w(px(width))
                .px(px(t.spacing_md))
                .truncate()
        };
        let row = || {
            div()
                .flex()
                .flex_none()
                .flex_row()
                .items_center()
                .h(px(t.row_height))
                .border_b_1()
                .border_color(t.line)
        };

        let mut list = div()
            .id("table-columns")
            .flex()
            .flex_col()
            .size_full()
            .overflow_y_scroll()
            .bg(t.bg_panel)
            .text_style(&::tokens::TEXT_BODY, t)
            .child(self.render_privileges(info.privileges))
            .child(
                row()
                    .bg(t.bg_app)
                    .text_style(&::tokens::TEXT_LABEL, t)
                    .text_color(t.ink_muted)
                    .child(cell(48.0).child("#"))
                    .child(cell(220.0).child("COLUMN"))
                    .child(cell(200.0).child("TYPE"))
                    .child(cell(80.0).child("NULLABLE"))
                    .child(cell(240.0).child("DEFAULT"))
                    .child(div().flex_1().min_w_0().px(px(t.spacing_md)).child("KEY")),
            );
        for (index, column) in info.columns.iter().enumerate() {
            let mut keys = Vec::new();
            if column.is_primary_key {
                keys.push("PK".to_string());
            }
            for fk in &info.foreign_keys {
                if fk.source_columns.contains(&column.name) {
                    keys.push(format!("FK → {}.{}", fk.target_schema, fk.target_table));
                }
            }
            list = list.child(
                row()
                    .text_color(t.ink_muted)
                    .child(
                        cell(48.0)
                            .text_color(t.ink_faint)
                            .child(format!("{}", index + 1)),
                    )
                    .child(cell(220.0).text_color(t.ink).child(column.name.clone()))
                    .child(
                        cell(200.0)
                            .text_style(&::tokens::TEXT_CODE_SMALL, t)
                            .child(column.data_type.clone()),
                    )
                    .child(cell(80.0).child(if column.nullable { "yes" } else { "no" }))
                    .child(
                        cell(240.0)
                            .text_color(t.ink_faint)
                            .child(column.default_expr.clone().unwrap_or_else(|| "—".into())),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .px(px(t.spacing_md))
                            .truncate()
                            .child(keys.join(", ")),
                    ),
            );
        }
        list.into_any_element()
    }

    fn render_privileges(&self, privileges: TablePrivileges) -> AnyElement {
        let t = &self.tokens;
        let mut row = div()
            .flex()
            .flex_none()
            .flex_row()
            .items_center()
            .gap(px(t.spacing_md))
            .px(px(t.spacing_md))
            .py(px(t.spacing_sm))
            .text_style(&::tokens::TEXT_SMALL, t)
            .child(div().text_color(t.ink_faint).child("Your grants"));
        for (label, allowed) in [
            ("SELECT", privileges.can_select),
            ("INSERT", privileges.can_insert),
            ("UPDATE", privileges.can_update),
            ("DELETE", privileges.can_delete),
        ] {
            row = row.child(
                div()
                    .text_color(if allowed { t.ink_muted } else { t.ink_faint })
                    .when(!allowed, |d| d.line_through())
                    .text_style(&::tokens::TEXT_CODE_SMALL, t)
                    .child(label),
            );
        }
        row.into_any_element()
    }

    fn render_table_ddl(
        &self,
        tab_id: u64,
        table: &TableTab,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let t = &self.tokens;
        let message = |text: String, color: gpui::Hsla| {
            div()
                .p(px(t.spacing_md))
                .text_style(&::tokens::TEXT_SMALL, t)
                .text_color(color)
                .child(text)
                .into_any_element()
        };
        let ddl = table.ddl.clone();
        let bar = div()
            .flex()
            .flex_none()
            .flex_row()
            .justify_end()
            .items_center()
            .gap(px(t.spacing_xs))
            .h(px(t.toolbar_height))
            .w_full()
            .px(px(t.spacing_md))
            .bg(t.bg_panel)
            .border_b_1()
            .border_color(t.line)
            .child(
                icon_button("ddl-refresh", IconName::Refresh, ButtonVariant::Ghost, t)
                    .tooltip(tooltip("Reload DDL"))
                    .on_click(cx.listener(move |this, _ev, _window, cx| {
                        this.load_ddl(tab_id);
                        cx.notify();
                    })),
            )
            .children(ddl.clone().map(|ddl| {
                button_with_icon(
                    "ddl-copy",
                    IconName::Copy,
                    "Copy DDL",
                    ButtonVariant::Secondary,
                    t,
                )
                .on_click(cx.listener(move |this, _ev, _window, cx| {
                    cx.write_to_clipboard(gpui::ClipboardItem::new_string(ddl.clone()));
                    this.notice = "DDL copied".into();
                    cx.notify();
                }))
            }));

        let body = if table.ddl_loading {
            message("Loading DDL…".into(), t.ink_faint)
        } else if let Some(error) = &table.ddl_error {
            message(format!("Failed to load DDL: {error}"), t.danger)
        } else if let Some(ddl) = &table.ddl {
            let mut lines = div()
                .id("ddl-code-scroll")
                .flex()
                .flex_col()
                .size_full()
                .overflow_y_scroll()
                .py(px(t.spacing_sm))
                .bg(t.bg_panel)
                .text_style(&::tokens::TEXT_CODE, t);
            for (index, line) in ddl.lines().enumerate() {
                lines = lines.child(
                    div()
                        .flex()
                        .flex_none()
                        .flex_row()
                        .gap(px(t.spacing_md))
                        .child(
                            div()
                                .flex_none()
                                .w(px(DDL_GUTTER_WIDTH))
                                .flex()
                                .justify_end()
                                .text_color(t.ink_faint)
                                .child(format!("{}", index + 1)),
                        )
                        .child(div().flex_1().min_w_0().text_color(t.ink_muted).child(
                            if line.is_empty() {
                                " ".to_string()
                            } else {
                                line.to_string()
                            },
                        )),
                );
            }
            lines.into_any_element()
        } else {
            message("No DDL returned.".into(), t.ink_faint)
        };

        div()
            .flex()
            .flex_col()
            .size_full()
            .child(bar)
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h(px(0.0))
                    .w_full()
                    .child(body),
            )
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identifiers_are_quoted_per_engine() {
        assert_eq!(
            table_data_query(DbEngine::Postgres, "crm", "balance", "", 200).unwrap(),
            "SELECT *\nFROM \"crm\".\"balance\"\nLIMIT 200;"
        );
        assert_eq!(
            table_data_query(DbEngine::MySql, "", "we`ird", "", 5).unwrap(),
            "SELECT *\nFROM `we``ird`\nLIMIT 5;"
        );
    }

    #[test]
    fn filter_becomes_the_where_clause() {
        let sql = table_data_query(DbEngine::Sqlite, "main", "t", " name = 'a;b'; ", 10).unwrap();
        assert!(sql.contains("\nWHERE name = 'a;b'\nLIMIT 10;"), "{sql}");
    }

    #[test]
    fn filter_cannot_add_a_second_statement() {
        for filter in ["1=1; delete from t", "true;drop table t;"] {
            assert!(
                table_data_query(DbEngine::Postgres, "public", "t", filter, 10).is_err(),
                "{filter}"
            );
        }
    }
}
