//! Every user action as data. Context menus, toolbar dropdowns, the command
//! palette and keyboard shortcuts all produce a [`UiCommand`].

use db_core::schema::ObjectKind;
use gpui::{ClipboardItem, Context, Window};
use ui_kit::ThemeExt as _;

use crate::editor_tab::RunScope;
use crate::profiles::generate_profile_id;
use crate::runtime::RuntimeCommand;

use super::table_tab::{TABLE_PAGE_LIMIT, TableSection, table_data_query};
use super::{FilePathDialogMode, InvokeDbView};

#[derive(Debug, Clone)]
pub(super) enum UiCommand {
    NewConnection,
    Connect(String),
    Disconnect(String),
    EditConnection(String),
    DuplicateConnection(String),
    /// Ask before deleting a saved connection.
    ConfirmDelete(String),
    RefreshConnection(String),
    RefreshSchema {
        profile_id: String,
        schema: String,
    },

    /// `None` keeps the connection of the current tab.
    NewQuery {
        profile_id: Option<String>,
    },
    OpenSql {
        profile_id: String,
        sql: String,
    },
    OpenObject {
        profile_id: String,
        schema: String,
        name: String,
        kind: ObjectKind,
        section: TableSection,
    },
    /// `SELECT ... LIMIT` in a new query tab, executed at once.
    SelectTop {
        profile_id: String,
        schema: String,
        name: String,
    },
    ErDiagram {
        profile_id: Option<String>,
        schema: Option<String>,
    },
    Monitor {
        profile_id: Option<String>,
    },
    SchemaDiff,
    Backup {
        profile_id: Option<String>,
    },
    ExportTable {
        profile_id: String,
        schema: String,
        table: String,
    },
    ImportTable {
        profile_id: String,
        schema: String,
        table: String,
    },
    Copy(String),

    /// Selection if there is one, else the statement at the cursor.
    Run,
    RunSelection,
    RunAll,
    Explain,
    Format,
    OpenFile,
    SaveFile,
    DuplicateTab,
    BindTab(String),

    BeginTx(u64),
    CommitTx(u64),
    RollbackTx(u64),

    ToggleSidebar,
    ToggleHistory,
    /// Switch between the dark and light themes, live.
    ToggleTheme,
    OpenPalette,
}

impl InvokeDbView {
    pub(super) fn run_command(
        &mut self,
        command: UiCommand,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.menu = None;
        self.palette = None;
        match command {
            UiCommand::NewConnection => self.open_new_profile_form(window, cx),
            UiCommand::Connect(id) => {
                self.active_profile_id = Some(id.clone());
                self.collapsed_connections.remove(&id);
                self.request_connect_profile(&id, window, cx);
                self.rebuild_schema_tree(cx);
            }
            UiCommand::Disconnect(id) => {
                self.request_disconnect_profile(&id, cx);
                self.rebuild_schema_tree(cx);
            }
            UiCommand::EditConnection(id) => self.open_edit_profile_form(&id, window, cx),
            UiCommand::DuplicateConnection(id) => self.duplicate_profile(&id, cx),
            UiCommand::ConfirmDelete(id) => self.delete_confirm = Some(id),
            UiCommand::RefreshConnection(id) => {
                self.refresh_connection(&id, cx);
                self.request_search_path_names(&id);
            }
            UiCommand::RefreshSchema { profile_id, schema } => {
                self.refresh_schema(&profile_id, &schema, cx);
                self.request_search_path_names(&profile_id);
            }

            UiCommand::NewQuery { profile_id } => {
                self.open_new_editor_tab(cx);
                if let Some(id) = profile_id {
                    self.bind_active_tab_profile(id.clone(), cx);
                    self.active_profile_id = Some(id.clone());
                    self.request_connect_profile(&id, window, cx);
                }
            }
            UiCommand::OpenSql { profile_id, sql } => {
                self.open_query_with_sql(profile_id, &sql, cx);
            }
            UiCommand::OpenObject {
                profile_id,
                schema,
                name,
                kind,
                section,
            } => self.open_object(&profile_id, &schema, &name, kind, section, cx),
            UiCommand::SelectTop {
                profile_id,
                schema,
                name,
            } => {
                let Some(engine) = self.engine_of(&profile_id) else {
                    return;
                };
                match table_data_query(engine, &schema, &name, "", TABLE_PAGE_LIMIT) {
                    Ok(sql) => {
                        self.open_query_with_sql(profile_id, &sql, cx);
                        self.run_active_editor(RunScope::All, cx);
                    }
                    Err(error) => self.notice = error,
                }
            }
            UiCommand::ErDiagram { profile_id, schema } => {
                self.open_er_diagram(profile_id, schema, cx);
            }
            UiCommand::Monitor { profile_id } => self.open_monitor(profile_id, cx),
            UiCommand::SchemaDiff => self.open_schema_diff(cx),
            UiCommand::Backup { profile_id } => {
                if let Some(id) = profile_id.or_else(|| self.context_profile_id()) {
                    self.active_profile_id = Some(id);
                }
                self.open_backup(cx);
            }
            UiCommand::ExportTable {
                profile_id,
                schema,
                table,
            } => self.open_export_for_schema_table(&profile_id, schema, table, cx),
            UiCommand::ImportTable {
                profile_id,
                schema,
                table,
            } => self.open_import_for_table(&profile_id, &schema, &table, cx),
            UiCommand::Copy(text) => {
                cx.write_to_clipboard(ClipboardItem::new_string(text.clone()));
                self.notice = format!("Copied {text}");
            }

            UiCommand::Run if self.active_is_query() => {
                self.run_editor_smart(cx);
                self.focus_editor = true;
            }
            UiCommand::RunSelection if self.active_is_query() => {
                self.run_active_editor(RunScope::Selection, cx);
                self.focus_editor = true;
            }
            UiCommand::RunAll if self.active_is_query() => {
                self.run_active_editor(RunScope::All, cx);
                self.focus_editor = true;
            }
            UiCommand::Explain if self.active_is_query() => self.open_explain(cx),
            UiCommand::Format if self.active_is_query() => {
                self.format_active_editor(cx);
                self.focus_editor = true;
            }
            UiCommand::OpenFile => {
                if !self.active_is_query() {
                    self.open_new_editor_tab(cx);
                }
                self.open_file_dialog(FilePathDialogMode::Open, window, cx);
            }
            UiCommand::SaveFile if self.active_is_query() => {
                self.save_active_sql_or_prompt(window, cx);
            }
            UiCommand::Run
            | UiCommand::RunSelection
            | UiCommand::RunAll
            | UiCommand::Explain
            | UiCommand::Format
            | UiCommand::SaveFile => self.notice = "Open a query tab first".into(),
            UiCommand::DuplicateTab => self.duplicate_active_tab(cx),
            UiCommand::BindTab(profile_id) => {
                self.bind_active_tab_profile(profile_id.clone(), cx);
                self.active_profile_id = Some(profile_id.clone());
                self.request_connect_profile(&profile_id, window, cx);
                self.focus_editor = true;
            }

            UiCommand::BeginTx(tab_id) => {
                let _ = self.runtime.try_send(RuntimeCommand::BeginTabTx { tab_id });
            }
            UiCommand::CommitTx(tab_id) => {
                let _ = self
                    .runtime
                    .try_send(RuntimeCommand::CommitTabTx { tab_id });
            }
            UiCommand::RollbackTx(tab_id) => {
                let _ = self
                    .runtime
                    .try_send(RuntimeCommand::RollbackTabTx { tab_id });
            }

            UiCommand::ToggleSidebar => self.sidebar_open = !self.sidebar_open,
            UiCommand::ToggleHistory => self.history_open = !self.history_open,
            UiCommand::ToggleTheme => self.toggle_theme(cx),
            UiCommand::OpenPalette => self.open_palette(window, cx),
        }
        cx.notify();
    }

    /// Switches dark / light live: the theme global, this view's tokens, and
    /// every shaped-text cache of the editors, result grids and schema tree,
    /// so no colour of the old theme stays on screen.
    fn toggle_theme(&mut self, cx: &mut Context<Self>) {
        ui_kit::toggle_theme(cx);
        self.tokens = cx.theme_tokens();
        for tab in &self.editor_tabs {
            tab.editor
                .update(cx, |editor, _| editor.invalidate_theme_cache());
        }
        for extras in self.tab_extras.values() {
            extras
                .grid_state
                .update(cx, |grid, _| grid.invalidate_theme_cache());
        }
        self.tree_state
            .update(cx, |tree, _| tree.invalidate_theme_cache());
    }

    fn duplicate_profile(&mut self, profile_id: &str, cx: &mut Context<Self>) {
        let Some(mut copy) = self
            .profiles
            .iter()
            .find(|p| p.profile.id == profile_id)
            .map(|rt| rt.profile.clone())
        else {
            return;
        };
        copy.id = generate_profile_id();
        copy.name = format!("{} copy", copy.name);
        let mut runtime = crate::profiles::ProfileRuntimeState::new(copy);
        if self.app_started {
            let _ = runtime.on_app_start();
        }
        self.profiles.push(runtime);
        self.persist_profiles();
        // Saved passwords are keyed by connection id, so the copy has none.
        self.notice = "Connection duplicated. Set its password in Edit connection.".into();
        self.rebuild_schema_tree(cx);
    }

    fn refresh_connection(&mut self, profile_id: &str, cx: &mut Context<Self>) {
        let schemas: Vec<String> = self
            .profiles
            .iter()
            .find(|p| p.profile.id == profile_id && p.is_connected())
            .map(|rt| rt.loaded_schemas.iter().cloned().collect())
            .unwrap_or_default();
        for schema in schemas {
            self.refresh_schema(profile_id, &schema, cx);
        }
    }

    /// Reload the objects of `schema`, forgetting tables that were dropped.
    fn refresh_schema(&mut self, profile_id: &str, schema: &str, cx: &mut Context<Self>) {
        let Some(rt) = self.profile_mut(profile_id) else {
            return;
        };
        if !rt.is_connected() {
            return;
        }
        let names: Vec<String> = rt
            .schema_cache
            .list_tables(schema)
            .into_iter()
            .chain(rt.schema_cache.list_views(schema))
            .map(|t| t.name.clone())
            .collect();
        for name in names {
            rt.schema_cache.remove_table(schema, &name);
        }
        rt.loaded_schemas.remove(schema);
        rt.loading_schemas.insert(schema.to_string());
        let _ = self.runtime.try_send(RuntimeCommand::LoadSchemaTables {
            profile_id: profile_id.to_string(),
            schema: schema.to_string(),
        });
        self.rebuild_schema_tree(cx);
    }
}
