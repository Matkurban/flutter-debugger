#![cfg_attr(not(test), deny(clippy::unwrap_used))]

pub mod console_color;
pub mod dart_uri;
pub mod ipc;
pub mod overlay;
pub mod session;

pub use console_color::colorize_dap_output;
pub use dart_uri::{
    clean_relative_segments, find_workspace_package_config, format_zed_file_uri,
    list_package_config_roots, resolve_dart_uri_to_local_path, rewrite_dart_output_paths,
};
pub use ipc::{DebugLibraryScope, ExceptionPauseMode, IpcRequest, IpcResponse};
pub use overlay::{OverlayState, ServiceOverlay};
pub use session::{
    ActiveSessionRecord, default_cache_dir, default_sessions_dir, is_pid_alive,
    list_active_sessions_in, normalize_project_key, select_best_session,
};
