//! Integration test suite for live database engines (`DATABASE_URL`, `MYSQL_URL`, and real SQLite).

#[cfg(test)]
pub mod mysql_it;
#[cfg(test)]
pub mod params_it;
#[cfg(test)]
pub mod pg_edit_tx;
#[cfg(test)]
pub mod sqlite_it;
#[cfg(test)]
pub mod ssh_it;
