//! Backup / restore dialog (Phase 8): pure state in [`state`], GPUI modal in
//! [`view`]. See [`state`] for the coordinator flow.

pub mod state;
pub mod view;

pub use state::{
    BackupDialogAction, BackupDialogEffect, BackupDialogState, BackupField, BackupMode,
    BackupResultSummary, BackupRunSpec, BackupToggle, DetectedTool, DialogStage, ToolStatus,
    detect_tool_blocking, format_bytes,
};
pub use view::render_backup_modal;
