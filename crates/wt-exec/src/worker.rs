use std::fs::{self, File, OpenOptions};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use wt_core::{ErrorCode, WtResult};

use crate::service::{reap_in_background, spawn_session};
use crate::{error, log::open_append_no_follow};

/// Holds an advisory file lock until the guard is dropped.
#[derive(Debug)]
pub struct ProvisionLock {
    file: File,
}

impl ProvisionLock {
    pub fn try_acquire(ws_dir: &Path) -> WtResult<Option<Self>> {
        let dir = ws_dir.join(".wt");
        fs::create_dir_all(&dir)?;
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(dir.join("provision.lock"))?;
        match fs2::FileExt::try_lock_exclusive(&file) {
            Ok(()) => Ok(Some(Self { file })),
            Err(err) if err.kind() == fs2::lock_contended_error().kind() => Ok(None),
            Err(err) => Err(err.into()),
        }
    }

    pub fn wait_timeout(ws_dir: &Path, timeout: Duration) -> WtResult<Self> {
        let start = Instant::now();
        loop {
            if let Some(lock) = Self::try_acquire(ws_dir)? {
                return Ok(lock);
            }
            let remaining = timeout.saturating_sub(start.elapsed());
            if remaining.is_zero() {
                return Err(error(
                    ErrorCode::ProvisionTimeout,
                    "Provisioning lock is busy",
                ));
            }
            thread::sleep(Duration::from_millis(20).min(remaining));
        }
    }
}

impl Drop for ProvisionLock {
    fn drop(&mut self) {
        // Closing alone can leave a short-lived lock in a concurrently forked child.
        let _ = fs2::FileExt::unlock(&self.file);
    }
}

pub fn spawn_detached_worker(exe: &Path, args: &[String], log_path: &Path) -> WtResult<u32> {
    let log = open_append_no_follow(log_path)?;
    let child = spawn_session(
        Command::new(exe)
            .args(args)
            .stdin(Stdio::null())
            .stdout(log.try_clone()?)
            .stderr(log),
    )?;
    let pid = child.id();
    reap_in_background(child);
    Ok(pid)
}
