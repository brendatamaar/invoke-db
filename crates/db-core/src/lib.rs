//! Core headless, OS-agnostic domain models, Sans-I/O state machines (`Q1`-`Q3`),
//! columnar result storage, indexed in-memory schema cache, and database driver traits.

pub mod backup;
pub mod connection;
pub mod diff;
pub mod driver;
pub mod edit_queue;
pub mod explain;
pub mod export;
pub mod import;
pub mod monitor;
pub mod schema;
pub mod session;
pub mod storage;

pub use connection::{
    ConnOwner, Fingerprint, ProfileCore, ProfileEffect, ProfileInput, ProfileState, SessionId,
    TransportKind,
};
pub use driver::{
    BoxFuture, CancelHandle, ConnectionConfig, Credentials, DbDriver, DbEngine, DbError, DbSession,
    Endpoint, MetadataSession, NamedParam, PageBatch, ParamValue, QuerySchema, SslMode,
    StatementResult, TextQueryOptions, TextResult,
};
pub use edit_queue::{
    CommitFailure, EditQueueEffect, EditQueueInput, EditQueueState, GridEditState, PendingEdits,
    RejectReason, RowEdit, SqlBatch, SqlStmt, TableGrants,
};
pub use schema::{
    ColumnInfo, ColumnPrivileges, DatabaseInfo, ForeignKeyInfo, FunctionInfo, FunctionParam,
    ObjectKind, SchemaCache, SchemaInfo, TableInfo, TablePrivileges,
};
pub use session::{
    CancelInfo, GridState, QueryId, SessionCore, SessionEffect, SessionInput, SessionMode,
    SessionState, StreamCursor, TabState, TxQuery,
};
pub use storage::{CellKind, ColumnData, ColumnMeta, NullBitmap, ResultPage, ResultTable};
