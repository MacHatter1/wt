use std::fs::{self, File};
use std::io;
use std::path::{Component, Path, PathBuf};

use globset::{GlobBuilder, GlobSetBuilder};
use wt_core::config::{ensure_contained_in_repo, validate_relative_pattern};
use wt_core::{ErrorCode, StructuredError, WtError, WtResult};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloneOutcome {
    Cloned,
    CopiedCrossVolume,
}

#[cfg(target_os = "macos")]
fn native_clone(src: &Path, dst: &Path) -> io::Result<()> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    let src = CString::new(src.as_os_str().as_bytes())?;
    let dst = CString::new(dst.as_os_str().as_bytes())?;
    const CLONE_NOFOLLOW: libc::c_uint = 0x0001; // <sys/clonefile.h>
    if unsafe { libc::clonefile(src.as_ptr(), dst.as_ptr(), CLONE_NOFOLLOW) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// The destination must be absent. Its parent must already exist.
pub fn clone_path(src: &Path, dst: &Path) -> WtResult<CloneOutcome> {
    let source = src.canonicalize()?;
    if dst
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
        .canonicalize()?
        .starts_with(&source)
    {
        return Err(path_error("clone destination is inside the source"));
    }
    #[cfg(target_os = "macos")]
    match native_clone(src, dst) {
        Ok(()) => return Ok(CloneOutcome::Cloned),
        Err(err) if matches!(err.raw_os_error(), Some(libc::EXDEV | libc::ENOTSUP)) => {}
        Err(err) => return Err(err.into()),
    }
    copy_path(src, dst)?;
    Ok(CloneOutcome::CopiedCrossVolume)
}

fn copy_path(src: &Path, dst: &Path) -> io::Result<()> {
    let metadata = fs::symlink_metadata(src)?;
    if metadata.is_symlink() {
        let target = fs::read_link(src)?;
        #[cfg(unix)]
        return std::os::unix::fs::symlink(target, dst);
        #[cfg(windows)]
        return if std::os::windows::fs::FileTypeExt::is_symlink_dir(&metadata.file_type()) {
            std::os::windows::fs::symlink_dir(target, dst)
        } else {
            std::os::windows::fs::symlink_file(target, dst)
        };
        #[cfg(not(any(unix, windows)))]
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "cannot copy symbolic link",
        ));
    }
    if metadata.is_dir() {
        fs::create_dir(dst)?;
        let result = (|| {
            for entry in fs::read_dir(src)? {
                let entry = entry?;
                copy_path(&entry.path(), &dst.join(entry.file_name()))?;
            }
            fs::set_permissions(dst, metadata.permissions())
        })();
        if result.is_err() {
            let _ = fs::remove_dir_all(dst);
        }
        return result;
    }
    if !metadata.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "cannot copy special file",
        ));
    }
    let mut source = File::open(src)?;
    let mut destination = File::create_new(dst)?;
    let result = io::copy(&mut source, &mut destination)
        .and_then(|_| destination.set_permissions(metadata.permissions()));
    drop(destination);
    if result.is_err() {
        let _ = fs::remove_file(dst);
    }
    result
}

pub fn same_volume(a: &Path, b: &Path) -> WtResult<bool> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Ok(fs::metadata(a)?.dev() == fs::metadata(b)?.dev())
    }
    #[cfg(not(unix))]
    {
        let a = a.canonicalize()?;
        let b = b.canonicalize()?;
        Ok(a.components().next() == b.components().next())
    }
}

fn path_error(message: impl Into<String>) -> WtError {
    WtError::structured(StructuredError::new(ErrorCode::PathEscape, message))
}

pub fn resolve_workspace_root(repo_root: &Path, id: &str) -> WtResult<PathBuf> {
    let mut components = Path::new(id).components();
    if !matches!(components.next(), Some(Component::Normal(part)) if part == id)
        || components.next().is_some()
    {
        return Err(path_error("workspace id must be a single path component"));
    }
    let repo_root = repo_root.canonicalize()?;
    let name = repo_root
        .file_name()
        .ok_or_else(|| path_error("repository has no directory name"))?;
    let mut name = name.to_os_string();
    name.push(".noindex");
    let parent = repo_root.parent().unwrap_or(&repo_root);
    let base = parent.join(".wt").join(&name);
    if fs::create_dir_all(&base).is_ok() && same_volume(&repo_root, &base)? && writable(&base)? {
        return Ok(base.join(id));
    }
    let common_dir = crate::git::git_common_dir(&repo_root)?;
    let base = common_dir.join("wt").join(name);
    fs::create_dir_all(&base)?;
    Ok(base.join(id))
}

fn writable(path: &Path) -> WtResult<bool> {
    #[cfg(unix)]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        let path = CString::new(path.as_os_str().as_bytes()).map_err(io::Error::other)?;
        Ok(unsafe { libc::access(path.as_ptr(), libc::W_OK | libc::X_OK) } == 0)
    }
    #[cfg(not(unix))]
    Ok(!fs::metadata(path)?.permissions().readonly())
}

/// Only call this for disposable caches and dependencies.
/// Sets the standard macOS sticky Time Machine exclusion xattr directly via
/// `setxattr(2)` with `XATTR_NOFOLLOW`, avoiding `tmutil`'s multi-second `backupd` XPC stall.
pub fn exclude_from_time_machine(path: &Path) -> WtResult<()> {
    #[cfg(target_os = "macos")]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;

        // Exact Apple binary plist encoding of "com.apple.backupd" (61 bytes).
        const TM_EXCLUDE_ATTR: &std::ffi::CStr = c"com.apple.metadata:com_apple_backup_excludeItem";
        const TM_EXCLUDE_VALUE: [u8; 61] = [
            98, 112, 108, 105, 115, 116, 48, 48, 95, 16, 17, 99, 111, 109, 46, 97, 112, 112, 108,
            101, 46, 98, 97, 99, 107, 117, 112, 100, 8, 0, 0, 0, 0, 0, 0, 1, 1, 0, 0, 0, 0, 0, 0,
            0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 28,
        ];

        let c_path = CString::new(path.as_os_str().as_bytes()).map_err(io::Error::other)?;
        let rc = unsafe {
            libc::setxattr(
                c_path.as_ptr(),
                TM_EXCLUDE_ATTR.as_ptr(),
                TM_EXCLUDE_VALUE.as_ptr().cast(),
                TM_EXCLUDE_VALUE.len(),
                0,
                libc::XATTR_NOFOLLOW,
            )
        };
        if rc != 0 {
            return Err(io::Error::last_os_error().into());
        }
    }
    #[cfg(not(target_os = "macos"))]
    let _ = path;
    Ok(())
}

/// Requires the caller to have verified the repository's secrets trust.
pub fn clone_trusted_files(
    repo_root: &Path,
    dst_root: &Path,
    patterns: &[String],
) -> WtResult<Vec<PathBuf>> {
    if patterns.is_empty() {
        return Ok(Vec::new());
    }
    let mut builder = GlobSetBuilder::new();
    let mut max_depth = 0;
    for pattern in patterns {
        validate_relative_pattern(pattern)?;
        let depth = if pattern.contains("**") || pattern.contains('[') {
            usize::MAX
        } else {
            pattern.split('/').count()
        };
        max_depth = max_depth.max(depth);
        let glob = GlobBuilder::new(pattern)
            .literal_separator(true)
            .build()
            .map_err(|err| {
                WtError::structured(StructuredError::new(
                    ErrorCode::InvalidArgs,
                    err.to_string(),
                ))
            })?;
        builder.add(glob);
    }
    let globs = builder.build().map_err(io::Error::other)?;
    let mut matches = Vec::new();
    collect_matches(
        repo_root,
        Path::new(""),
        &globs,
        max_depth,
        false,
        &mut matches,
    )?;
    let dst_root = dst_root.canonicalize()?;
    for (relative, source) in &matches {
        let mut parent = dst_root.clone();
        for component in relative.parent().unwrap_or(Path::new("")).components() {
            parent.push(component);
            match fs::create_dir(&parent) {
                Ok(()) => {}
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
                    if !fs::symlink_metadata(&parent)?.is_dir() {
                        return Err(path_error(format!(
                            "unsafe clone destination: {}",
                            parent.display()
                        )));
                    }
                }
                Err(err) => return Err(err.into()),
            }
        }
        clone_path(source, &dst_root.join(relative))?;
    }
    Ok(matches.into_iter().map(|(relative, _)| relative).collect())
}

fn clone_source_preserving_dir_symlink(
    entry_path: PathBuf,
    canonical_target: PathBuf,
    is_symlink: bool,
) -> PathBuf {
    if is_symlink && canonical_target.is_dir() {
        entry_path
    } else {
        canonical_target
    }
}

fn collect_matches(
    root: &Path,
    dir: &Path,
    globs: &globset::GlobSet,
    depth: usize,
    covered: bool,
    matches: &mut Vec<(PathBuf, PathBuf)>,
) -> WtResult<()> {
    let mut entries = fs::read_dir(root.join(dir))?.collect::<io::Result<Vec<_>>>()?;
    entries.sort_unstable_by_key(|entry| entry.file_name());
    for entry in entries {
        let relative = dir.join(entry.file_name());
        if relative == Path::new(".git") {
            continue;
        }
        let matched = globs.is_match(&relative);
        let kind = entry.file_type()?;
        if covered || matched {
            let source = ensure_contained_in_repo(root, &relative)?;
            if !covered {
                let source =
                    clone_source_preserving_dir_symlink(entry.path(), source, kind.is_symlink());
                matches.push((relative.clone(), source));
            }
        }
        if kind.is_dir() && (depth > 1 || covered || matched) {
            collect_matches(
                root,
                &relative,
                globs,
                depth.saturating_sub(1),
                covered || matched,
                matches,
            )?;
        }
    }
    Ok(())
}
