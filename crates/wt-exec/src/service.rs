use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use wt_core::{ErrorCode, ProcessIdentity, ServiceState, WtResult};

use crate::redact::{CHUNK_SIZE, Redactor};
use crate::{error, load_env_file, log::open_regular_log_no_follow, validate_component};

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
    start(opts, &[], None).map(|(state, _)| state)
}

pub fn start_service_with_redactions(
    opts: ServiceStartOptions,
    extra_secrets: &[String],
) -> WtResult<(ServiceState, ProcessIdentity)> {
    let boot_id = current_boot_id();
    if boot_id.is_empty() {
        return Err(error(
            ErrorCode::Internal,
            "Could not read the system boot identity",
        ));
    }
    let (state, identity) = start(opts, extra_secrets, Some(boot_id))?;
    Ok((
        state,
        identity.expect("verified startup always provides an identity"),
    ))
}

fn start(
    opts: ServiceStartOptions,
    extra_secrets: &[String],
    boot_id: Option<String>,
) -> WtResult<(ServiceState, Option<ProcessIdentity>)> {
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
    let redactor = Redactor::new(&env, extra_secrets, 1);
    if redactor.is_empty() {
        command.stdout(log.try_clone()?).stderr(log);
    } else {
        let (reader, writer) = UnixStream::pair()?;
        command
            .stdout(OwnedFd::from(writer.try_clone()?))
            .stderr(OwnedFd::from(writer));
        spawn_log_reader(reader, log, redactor)?;
    }
    let child = spawn_session(&mut command)?;
    drop(command);
    let pid = child.id();
    let pgid = pid as i32;
    let identity = if let Some(boot_id) = boot_id {
        let Some(started_at_us) = process_start_time_us(pid) else {
            // The session leader is our unreaped child, so its PID and PGID are still reserved.
            let _ = signal_group(pgid, libc::SIGKILL);
            reap_in_background(child);
            return Err(error(
                ErrorCode::Internal,
                "Could not identify service process",
            ));
        };
        Some(ProcessIdentity {
            pid,
            pgid,
            started_at_us,
            boot_id,
        })
    } else {
        None
    };
    reap_in_background(child);
    let healthy = match opts.health {
        None => group_exists(pgid).map_err(Into::into),
        Some(ref script) => wait_for_health(pgid, opts.ready_timeout, || shell(script)),
    };
    match healthy {
        Ok(healthy) => Ok((
            ServiceState {
                name: opts.name,
                pid,
                pgid,
                url: opts.url,
                healthy,
            },
            identity,
        )),
        Err(err) => {
            if let Some(identity) = &identity {
                let _ = stop_verified_service_with_grace(identity, Duration::ZERO);
            } else {
                let _ = stop_owned_service(pid, pgid, Duration::ZERO);
            }
            Err(err)
        }
    }
}

// A service can outlive this process. The forked reader owns only its input socket and
// log. Between fork and _exit it uses preallocated storage and async-signal-safe I/O.
fn spawn_log_reader(reader: UnixStream, log: File, mut redactor: Redactor) -> io::Result<()> {
    let input = reader.as_raw_fd();
    let output = log.as_raw_fd();
    let fd_limit = unsafe { libc::getdtablesize() };
    let pid = unsafe {
        let mut all = std::mem::zeroed();
        let mut old = std::mem::zeroed();
        libc::sigfillset(&mut all);
        let result = libc::pthread_sigmask(libc::SIG_SETMASK, &all, &mut old);
        if result != 0 {
            return Err(io::Error::from_raw_os_error(result));
        }
        let pid = libc::fork();
        if pid == 0 {
            if libc::setsid() == -1 {
                libc::_exit(1);
            }
            for fd in 0..fd_limit {
                if fd != input && fd != output {
                    libc::close(fd);
                }
            }
            libc::_exit(i32::from(
                copy_redacted(input, output, &mut redactor).is_err(),
            ));
        }
        let fork_error = (pid < 0).then(io::Error::last_os_error);
        libc::pthread_sigmask(libc::SIG_SETMASK, &old, std::ptr::null_mut());
        if let Some(err) = fork_error {
            return Err(err);
        }
        pid
    };
    thread::spawn(move || {
        while unsafe { libc::waitpid(pid, std::ptr::null_mut(), 0) } < 0 {
            if io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
                break;
            }
        }
    });
    Ok(())
}

fn copy_redacted(input: RawFd, output: RawFd, redactor: &mut Redactor) -> io::Result<()> {
    let mut buf = [0; CHUNK_SIZE];
    let mut log = [0; CHUNK_SIZE];
    loop {
        let n = unsafe { libc::read(input, buf.as_mut_ptr().cast(), buf.len()) };
        if n < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        let mut used = 0;
        redactor.push(&buf[..n as usize], n == 0, |mut bytes| {
            while !bytes.is_empty() {
                let count = bytes.len().min(log.len() - used);
                log[used..used + count].copy_from_slice(&bytes[..count]);
                used += count;
                bytes = &bytes[count..];
                if used == log.len() {
                    write_fd(output, &log)?;
                    used = 0;
                }
            }
            Ok(())
        })?;
        write_fd(output, &log[..used])?;
        if n == 0 {
            return Ok(());
        }
    }
}

fn write_fd(fd: RawFd, mut bytes: &[u8]) -> io::Result<()> {
    while !bytes.is_empty() {
        let n = unsafe { libc::write(fd, bytes.as_ptr().cast(), bytes.len()) };
        match n {
            n if n > 0 => bytes = &bytes[n as usize..],
            0 => return Err(io::ErrorKind::WriteZero.into()),
            _ => {
                let err = io::Error::last_os_error();
                if err.kind() != io::ErrorKind::Interrupted {
                    return Err(err);
                }
            }
        }
    }
    Ok(())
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

#[cfg(target_os = "macos")]
pub fn current_boot_id() -> String {
    let mut mib = [libc::CTL_KERN, libc::KERN_BOOTTIME];
    let mut time = std::mem::MaybeUninit::<libc::timeval>::uninit();
    let mut size = size_of::<libc::timeval>();
    // SAFETY: both pointers describe writable storage of the specified sizes.
    let result = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            mib.len() as u32,
            time.as_mut_ptr().cast(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    if result != 0 || size != size_of::<libc::timeval>() {
        return String::new();
    }
    // SAFETY: sysctl returned a complete timeval.
    let time = unsafe { time.assume_init() };
    format!("{}.{:06}", time.tv_sec, time.tv_usec)
}

#[cfg(target_os = "linux")]
pub fn current_boot_id() -> String {
    std::fs::read_to_string("/proc/sys/kernel/random/boot_id")
        .map(|id| id.trim().to_owned())
        .unwrap_or_default()
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub fn current_boot_id() -> String {
    String::new()
}

#[cfg(target_os = "macos")]
pub fn process_start_time_us(pid: u32) -> Option<u64> {
    let pid = libc::pid_t::try_from(pid).ok().filter(|pid| *pid > 0)?;
    let mut info = std::mem::MaybeUninit::<libc::proc_bsdinfo>::uninit();
    let size = size_of::<libc::proc_bsdinfo>() as libc::c_int;
    // SAFETY: info is aligned, writable storage of the requested output size.
    let count = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTBSDINFO,
            0,
            info.as_mut_ptr().cast(),
            size,
        )
    };
    if count != size {
        return None;
    }
    // SAFETY: proc_pidinfo returned a complete proc_bsdinfo.
    let info = unsafe { info.assume_init() };
    if info.pbi_pid != pid as u32 || info.pbi_status == libc::SZOMB {
        return None;
    }
    info.pbi_start_tvsec
        .checked_mul(1_000_000)?
        .checked_add(info.pbi_start_tvusec)
}

/// On Linux the timestamp is relative to boot, with the kernel's clock-tick resolution.
#[cfg(target_os = "linux")]
pub fn process_start_time_us(pid: u32) -> Option<u64> {
    if pid == 0 {
        return None;
    }
    let stat = std::fs::read(format!("/proc/{pid}/stat")).ok()?;
    // Field 2 (comm) can include whitespace and right parentheses. Field 3 follows the last ')'.
    let fields = &stat[stat.iter().rposition(|&byte| byte == b')')? + 1..];
    let mut fields = fields
        .split(|byte| byte.is_ascii_whitespace())
        .filter(|part| !part.is_empty());
    if matches!(fields.next()?, b"Z" | b"X" | b"x") {
        return None;
    }
    let ticks: u64 = std::str::from_utf8(fields.nth(18)?).ok()?.parse().ok()?;
    let hz = u64::try_from(unsafe { libc::sysconf(libc::_SC_CLK_TCK) }).ok()?;
    ticks.checked_mul(1_000_000)?.checked_div(hz)
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub fn process_start_time_us(_pid: u32) -> Option<u64> {
    None
}

pub fn verify_process_identity(identity: &ProcessIdentity) -> bool {
    validate_pgid(identity.pgid).is_ok()
        && !identity.boot_id.is_empty()
        && identity.boot_id == current_boot_id()
        && process_pgid(identity.pid) == Some(identity.pgid)
        && process_start_time_us(identity.pid) == Some(identity.started_at_us)
}

pub fn stop_verified_service(identity: &ProcessIdentity) -> WtResult<bool> {
    stop_verified_service_with_grace(identity, Duration::from_secs(2))
}

fn stop_verified_service_with_grace(identity: &ProcessIdentity, grace: Duration) -> WtResult<bool> {
    if !verify_process_identity(identity) {
        return Ok(false);
    }
    stop_group(identity.pgid, grace, || verify_process_identity(identity))
}

pub fn stop_owned_service(pid: u32, pgid: i32, grace: Duration) -> WtResult<()> {
    validate_pgid(pgid)?;
    if !owns_group(pid, pgid) {
        return Err(crate::error(
            wt_core::ErrorCode::InvalidArgs,
            "Service PID is absent or belongs to a different process group",
        ));
    }
    stop_group(pgid, grace, || owns_group(pid, pgid)).map(|_| ())
}

fn owns_group(pid: u32, pgid: i32) -> bool {
    is_process_alive(pid) && process_pgid(pid) == Some(pgid)
}

pub fn stop_process_group(pgid: i32, grace: Duration) -> WtResult<()> {
    validate_pgid(pgid)?;
    stop_group(pgid, grace, || true).map(|_| ())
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

fn stop_group(pgid: i32, grace: Duration, still_owned: impl Fn() -> bool) -> WtResult<bool> {
    if !signal_group(pgid, libc::SIGTERM)? {
        return Ok(false);
    }
    let start = Instant::now();
    loop {
        let remaining = grace.saturating_sub(start.elapsed());
        if remaining.is_zero() {
            if still_owned() {
                signal_group(pgid, libc::SIGKILL)?;
            }
            return Ok(true);
        }
        if !group_exists(pgid)? {
            return Ok(true);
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
