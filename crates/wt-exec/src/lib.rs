//! Token-efficient command runner, command-aware output reducers,
//! normalized failure fingerprinting, service supervisor, and detached provisioning worker.

#![cfg(unix)]

mod log;
mod reduce;
mod runner;
mod service;
mod worker;

pub use reduce::{
    ReducerKind, compute_fingerprint, detect_reducer, reduce_output, strip_ansi_and_progress,
};
pub use runner::{
    LogPage, RunOptions, load_env_file, read_log_page, run_in_workspace,
    run_in_workspace_with_redactions,
};
pub use service::{
    ServiceStartOptions, is_process_alive, process_pgid, start_service, stop_owned_service,
    stop_process_group,
};
pub use worker::{ProvisionLock, spawn_detached_worker};

use wt_core::{ErrorCode, StructuredError, WtError, WtResult};

fn error(code: ErrorCode, message: impl Into<String>) -> WtError {
    WtError::structured(StructuredError::new(code, message))
}

fn validate_component(name: &str) -> WtResult<()> {
    if name.is_empty()
        || !name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    {
        return Err(error(ErrorCode::InvalidArgs, "Invalid log identifier"));
    }
    Ok(())
}
