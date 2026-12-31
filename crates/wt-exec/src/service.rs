use std::io;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use wt_core::{ServiceState, WtResult};

use crate::{load_env_file, log::open_regular_log_no_follow, validate_component};

const POLL_INTERVAL: Duration = Duration::from_millis(20);

#[derive(Debug, Clone)]
pub struct ServiceStartOptions {
    pub cwd: PathBuf,
    pub name: String,
    pub cmd: String,
    pub health: Option<String>,
    pub ready_timeout: Duration,
    pub url: Option<String>,
}

pub fn start_service(opts: ServiceStartOptions) -> WtResult<ServiceState> {
    validate_component(&opts.name)?;
    let env = load_env_file(&opts.cwd.join(".env.wt"))?;
    let log = open_regular_log_no_follow(
        &opts.cwd,
        &Path::new(".wt/logs").join(format!("service-{}.log", opts.name)),
    )?;
    let shell = |script: &str| {
        let mut command = Command::new("/bin/sh");
        command
            .args(["-c", script])
            .current_dir(&opts.cwd)
            .envs(&env)
            .stdin(Stdio::null());
        command
    };
    let mut command = shell(&opts.cmd);
    command.stdout(log.try_clone()?).stderr(log);
    let child = spawn_session(&mut command)?;
    let pid = child.id();
    let pgid = pid as i32;
    reap_in_background(child);
    let healthy = match opts.health {
        None => group_exists(pgid)?,
        Some(ref script) => match wait_for_health(pgid, opts.ready_timeout, || shell(script)) {
            Ok(healthy) => healthy,
            Err(err) => {
                let _ = stop_owned_service(pid, pgid, Duration::ZERO);
                return Err(err);
            }
        },
    };
    Ok(ServiceState {
        name: opts.name,
        pid,
        pgid,
        url: opts.url,
        healthy,
    })
}

fn wait_for_health(
    service_pgid: i32,
    timeout: Duration,
    probe: impl Fn() -> Command,
) -> WtResult<bool> {
    let start = Instant::now();
    while start.elapsed() < timeout && group_exists(service_pgid)? {
        let mut command = probe();
        command.stdout(Stdio::null()).stderr(Stdio::null());
        let mut child = spawn_session(&mut command)?;
        loop {
            if let Some(status) = child.try_wait()? {
                if status.success() {
                    return Ok(group_exists(service_pgid)?);
                }
                break;
            }
            let remaining = timeout.saturating_sub(start.elapsed());
            if remaining.is_zero() {
                let result = stop_owned_service(child.id(), child.id() as i32, Duration::ZERO);
                reap_in_background(child);
                result?;
                return Ok(false);
            }
            thread::sleep(POLL_INTERVAL.min(remaining));
        }
        thread::sleep(POLL_INTERVAL.min(timeout.saturating_sub(start.elapsed())));
    }
    Ok(false)
}

pub(crate) fn spawn_session(command: &mut Command) -> io::Result<Child> {
    // SAFETY: the callback only makes an async-signal-safe syscall and reads errno.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    command.spawn()
}

pub(crate) fn reap_in_background(mut child: Child) {
    thread::spawn(move || {
        let _ = child.wait();
    });
}

pub fn process_pgid(pid: u32) -> Option<i32> {
    let pid = libc::pid_t::try_from(pid).ok().filter(|pid| *pid > 0)?;
    let pgid = unsafe { libc::getpgid(pid) };
    (pgid > 0).then_some(pgid)
}

pub fn is_process_alive(pid: u32) -> bool {
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        return false;
    };
    pid > 0
        && (unsafe { libc::kill(pid, 0) } == 0
            || io::Error::last_os_error().raw_os_error() == Some(libc::EPERM))
}

pub fn stop_owned_service(pid: u32, pgid: i32, grace: Duration) -> WtResult<()> {
    validate_pgid(pgid)?;
    if !owns_group(pid, pgid) {
        return Err(crate::error(
            wt_core::ErrorCode::InvalidArgs,
            "Service PID is absent or belongs to a different process group",
        ));
    }
    stop_group(pgid, grace, || owns_group(pid, pgid))
}

fn owns_group(pid: u32, pgid: i32) -> bool {
    is_process_alive(pid) && process_pgid(pid) == Some(pgid)
}

pub fn stop_process_group(pgid: i32, grace: Duration) -> WtResult<()> {
    validate_pgid(pgid)?;
    stop_group(pgid, grace, || true)
}

fn validate_pgid(pgid: i32) -> WtResult<()> {
    if pgid <= 1 || pgid == unsafe { libc::getpgrp() } {
        return Err(crate::error(
            wt_core::ErrorCode::InvalidArgs,
            "Unsafe process group ID",
        ));
    }
    Ok(())
}

fn stop_group(pgid: i32, grace: Duration, still_owned: impl Fn() -> bool) -> WtResult<()> {
    if !signal_group(pgid, libc::SIGTERM)? {
        return Ok(());
    }
    let start = Instant::now();
    loop {
        let remaining = grace.saturating_sub(start.elapsed());
        if remaining.is_zero() {
            if still_owned() {
                signal_group(pgid, libc::SIGKILL)?;
            }
            return Ok(());
        }
        if !group_exists(pgid)? {
            return Ok(());
        }
        thread::sleep(POLL_INTERVAL.min(remaining));
    }
}

fn group_exists(pgid: i32) -> io::Result<bool> {
    signal_group(pgid, 0)
}

fn signal_group(pgid: i32, signal: i32) -> io::Result<bool> {
    if unsafe { libc::kill(-pgid, signal) } == 0 {
        return Ok(true);
    }
    let err = io::Error::last_os_error();
    match err.raw_os_error() {
        Some(libc::ESRCH) => Ok(false),
        Some(libc::EPERM) if signal == 0 => Ok(true),
        _ => Err(err),
    }
}
