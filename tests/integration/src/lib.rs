//! Integration test suite for live database engines (`DATABASE_URL`, `MYSQL_URL`, and real SQLite).

#[cfg(test)]
pub mod backup_it;
#[cfg(test)]
pub mod diff_it;
#[cfg(test)]
pub mod explain_it;
#[cfg(test)]
pub mod import_it;
#[cfg(test)]
pub mod monitor_it;
#[cfg(test)]
pub mod mysql_it;
#[cfg(test)]
pub mod params_it;
#[cfg(test)]
pub mod pg_edit_tx;
#[cfg(test)]
pub mod pg_privileges_it;
#[cfg(test)]
pub mod pg_search_path_it;
#[cfg(test)]
pub mod pg_types_it;
#[cfg(test)]
pub mod sqlite_it;
#[cfg(test)]
pub mod ssh_it;
#[cfg(test)]
pub mod tool_query_it;
#[cfg(test)]
pub mod tool_runtime_it;
