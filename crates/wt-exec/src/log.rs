use std::ffi::{CStr, CString};
use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path};

use wt_core::{ErrorCode, WtResult};

use crate::error;

const DIRECTORY: libc::c_int = libc::O_RDONLY | libc::O_DIRECTORY;

fn path_escape() -> wt_core::WtError {
    error(
        ErrorCode::PathEscape,
        "Log path must lead to a regular file without symlinks",
    )
}

fn open_at(parent: libc::c_int, name: &CStr, flags: libc::c_int) -> io::Result<File> {
    // Nonblocking open lets us reject a FIFO without waiting for a peer.
    let fd = unsafe {
        libc::openat(
            parent,
            name.as_ptr(),
            flags | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK,
            0o600,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { File::from_raw_fd(fd) })
}

fn open_relative(mut parent: File, path: &Path, flags: libc::c_int) -> WtResult<File> {
    if path
        .components()
        .any(|component| !matches!(component, Component::Normal(_)))
    {
        return Err(path_escape());
    }
    let mut components = path.components().peekable();
    while let Some(component) = components.next() {
        let Component::Normal(name) = component else {
            return Err(path_escape());
        };
        let name = CString::new(name.as_bytes()).map_err(|_| path_escape())?;
        let fd = parent.as_raw_fd();
        if components.peek().is_none() {
            let file = open_at(fd, &name, flags).map_err(|err| {
                let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
                let found = unsafe {
                    libc::fstatat(
                        fd,
                        name.as_ptr(),
                        stat.as_mut_ptr(),
                        libc::AT_SYMLINK_NOFOLLOW,
                    )
                } == 0;
                if err.raw_os_error() == Some(libc::ELOOP)
                    || (found
                        && unsafe { stat.assume_init().st_mode } & libc::S_IFMT != libc::S_IFREG)
                {
                    path_escape()
                } else {
                    err.into()
                }
            })?;
            if !file.metadata()?.is_file() {
                return Err(path_escape());
            }
            return Ok(file);
        }

        let mut dir = open_at(fd, &name, DIRECTORY);
        if dir
            .as_ref()
            .is_err_and(|err| err.kind() == io::ErrorKind::NotFound)
            && flags & libc::O_CREAT != 0
        {
            if unsafe { libc::mkdirat(fd, name.as_ptr(), 0o777) } == -1 {
                let err = io::Error::last_os_error();
                if err.kind() != io::ErrorKind::AlreadyExists {
                    return Err(err.into());
                }
            }
            dir = open_at(fd, &name, DIRECTORY);
        }
        parent = dir.map_err(|err| match err.raw_os_error() {
            Some(libc::ELOOP | libc::ENOTDIR) => path_escape(),
            _ => err.into(),
        })?;
    }
    Err(path_escape())
}

fn open_workspace_log(base: &Path, path: &Path, flags: libc::c_int) -> WtResult<File> {
    let base = CString::new(base.as_os_str().as_bytes()).map_err(|_| path_escape())?;
    let anchor =
        open_at(libc::AT_FDCWD, &base, DIRECTORY).map_err(|err| match err.raw_os_error() {
            Some(libc::ELOOP | libc::ENOTDIR) => path_escape(),
            _ => err.into(),
        })?;
    open_relative(anchor, path, flags)
}

const APPEND: libc::c_int = libc::O_WRONLY | libc::O_CREAT | libc::O_APPEND;

pub(crate) fn open_regular_log_no_follow(base_dir: &Path, rel_path: &Path) -> WtResult<File> {
    open_workspace_log(base_dir, rel_path, APPEND)
}

pub(crate) fn create_regular_log_no_follow(base_dir: &Path, rel_path: &Path) -> WtResult<File> {
    open_workspace_log(base_dir, rel_path, APPEND | libc::O_EXCL)
}

fn open_path(path: &Path, flags: libc::c_int) -> WtResult<File> {
    // macOS exposes these system directories through fixed aliases at the root.
    #[cfg(target_os = "macos")]
    for (alias, directory) in [("/var", "/private/var"), ("/tmp", "/private/tmp")] {
        if let Ok(relative) = path.strip_prefix(alias) {
            return open_relative(
                open_at(libc::AT_FDCWD, c"/", DIRECTORY)?,
                &Path::new(&directory[1..]).join(relative),
                flags,
            );
        }
    }
    let (anchor, relative) = match path.strip_prefix("/") {
        Ok(relative) => (c"/", relative),
        Err(_) => (c".", path.strip_prefix(".").unwrap_or(path)),
    };
    open_relative(open_at(libc::AT_FDCWD, anchor, DIRECTORY)?, relative, flags)
}

pub(crate) fn open_append_no_follow(path: &Path) -> WtResult<File> {
    open_path(path, APPEND)
}

pub(crate) fn open_read_no_follow(path: &Path) -> WtResult<File> {
    open_path(path, libc::O_RDONLY)
}
