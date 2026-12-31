use std::collections::HashSet;
use std::ffi::OsStr;
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use wt_core::{ErrorCode, StructuredError, WtError, WtResult};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GitWorktreeEntry {
    pub path: PathBuf,
    pub head: Option<String>,
    /// Full Git ref, such as refs/heads/main.
    pub branch: Option<String>,
    pub prunable: bool,
    pub locked: bool,
    pub bare: bool,
    pub detached: bool,
}

fn error(code: ErrorCode, message: impl Into<String>) -> WtError {
    WtError::structured(StructuredError::new(code, message))
}

fn git(cwd: &Path) -> Command {
    let mut command = Command::new("git");
    command.arg("-C").arg(cwd);
    for variable in ["GIT_DIR", "GIT_INDEX_FILE", "GIT_WORK_TREE"] {
        command.env_remove(variable);
    }
    command
}

fn checked(output: Output, code: ErrorCode) -> WtResult<Vec<u8>> {
    if output.status.success() {
        Ok(output.stdout)
    } else {
        Err(error(code, String::from_utf8_lossy(&output.stderr).trim()))
    }
}

fn run(cwd: &Path, args: impl IntoIterator<Item = impl AsRef<OsStr>>) -> WtResult<Vec<u8>> {
    checked(git(cwd).args(args).output()?, ErrorCode::GitFailed)
}

fn path_from_bytes(bytes: &[u8]) -> PathBuf {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        PathBuf::from(OsStr::from_bytes(bytes))
    }
    #[cfg(not(unix))]
    PathBuf::from(String::from_utf8_lossy(bytes).into_owned())
}

pub fn git_version() -> WtResult<(u32, u32, u32)> {
    let output = checked(
        Command::new("git").arg("--version").output()?,
        ErrorCode::GitFailed,
    )?;
    let version = String::from_utf8_lossy(&output);
    let mut parts = version
        .trim()
        .strip_prefix("git version ")
        .unwrap_or_default()
        .split('.');
    let mut next = || {
        parts
            .next()
            .and_then(|part| part.split(|c: char| !c.is_ascii_digit()).next())
            .and_then(|part| part.parse::<u32>().ok())
    };
    match (next(), next(), next()) {
        (Some(major), Some(minor), Some(patch)) => Ok((major, minor, patch)),
        _ => Err(error(
            ErrorCode::GitFailed,
            format!("unexpected Git version: {}", version.trim()),
        )),
    }
}

pub fn supports_relative_worktrees(ver: (u32, u32, u32)) -> bool {
    ver >= (2, 48, 0)
}

fn rev_path(cwd: &Path, arg: &str) -> WtResult<PathBuf> {
    let output = checked(
        git(cwd)
            .args(["rev-parse", "--path-format=absolute", arg])
            .output()?,
        ErrorCode::NotARepo,
    )?;
    Ok(path_from_bytes(
        output.strip_suffix(b"\n").unwrap_or(&output),
    ))
}

pub fn repo_root(cwd: &Path) -> WtResult<PathBuf> {
    rev_path(cwd, "--show-toplevel")
}

pub fn git_dir(cwd: &Path) -> WtResult<PathBuf> {
    rev_path(cwd, "--git-dir")
}

pub fn git_common_dir(cwd: &Path) -> WtResult<PathBuf> {
    rev_path(cwd, "--git-common-dir")
}

pub fn is_linked_worktree(cwd: &Path) -> WtResult<bool> {
    Ok(git_dir(cwd)? != git_common_dir(cwd)?)
}

pub fn worktree_list_porcelain(repo_root: &Path) -> WtResult<Vec<GitWorktreeEntry>> {
    let output = run(repo_root, ["worktree", "list", "--porcelain", "-z"])?;
    let mut entries: Vec<GitWorktreeEntry> = Vec::new();
    for field in output.split(|byte| *byte == 0) {
        let (key, value) = field
            .iter()
            .position(|byte| *byte == b' ')
            .map_or((field, &[][..]), |i| (&field[..i], &field[i + 1..]));
        if key == b"worktree" {
            entries.push(GitWorktreeEntry {
                path: path_from_bytes(value),
                ..Default::default()
            });
        } else if let Some(entry) = entries.last_mut() {
            match key {
                b"HEAD" => entry.head = Some(String::from_utf8_lossy(value).into_owned()),
                b"branch" => entry.branch = Some(String::from_utf8_lossy(value).into_owned()),
                b"prunable" => entry.prunable = true,
                b"locked" => entry.locked = true,
                b"bare" => entry.bare = true,
                b"detached" => entry.detached = true,
                _ => {}
            }
        }
    }
    Ok(entries)
}

pub fn validate_sparse_dirs(sparse_dirs: &[String]) -> WtResult<()> {
    for dir in sparse_dirs {
        let trimmed = dir.trim_end_matches('/');
        if trimmed.is_empty()
            || trimmed == "."
            || trimmed.starts_with('-')
            || trimmed.contains(['*', '?', '[', ']', '\0'])
        {
            return Err(WtError::structured(StructuredError::new(
                ErrorCode::PathEscape,
                format!("invalid sparse directory: {dir}"),
            )));
        }
        wt_core::config::validate_relative_pattern(trimmed)?;
    }
    Ok(())
}

pub fn worktree_add(
    repo_root: &Path,
    dst_path: &Path,
    base_ref: &str,
    branch: Option<&str>,
    detached: bool,
) -> WtResult<()> {
    worktree_add_sparse(repo_root, dst_path, base_ref, branch, detached, &[])
}

pub fn worktree_add_sparse(
    repo_root: &Path,
    dst_path: &Path,
    base_ref: &str,
    branch: Option<&str>,
    detached: bool,
    sparse_dirs: &[String],
) -> WtResult<()> {
    validate_sparse_dirs(sparse_dirs)?;
    let mut args = vec![OsStr::new("worktree"), OsStr::new("add")];
    if !sparse_dirs.is_empty() {
        args.push(OsStr::new("--no-checkout"));
    }
    if detached {
        args.push(OsStr::new("--detach"));
    } else if let Some(branch) = branch {
        args.extend([OsStr::new("-b"), OsStr::new(branch)]);
    }
    args.extend([OsStr::new("--"), dst_path.as_os_str(), OsStr::new(base_ref)]);
    run(repo_root, args)?;
    if !sparse_dirs.is_empty() {
        let mut set_args = vec![
            OsStr::new("sparse-checkout"),
            OsStr::new("set"),
            OsStr::new("--cone"),
            OsStr::new("--"),
        ];
        for dir in sparse_dirs {
            set_args.push(OsStr::new(dir.trim_end_matches('/')));
        }
        run(dst_path, set_args)?;
        run(dst_path, ["checkout"])?;
    }
    Ok(())
}

fn path_in_sparse_cone(rel_path: &str, sparse_dirs: &[String]) -> bool {
    let Some((parent, _)) = rel_path.rsplit_once('/') else {
        return true;
    };
    sparse_dirs.iter().any(|dir| {
        let prefix = dir.trim_end_matches('/');
        rel_path == prefix
            || rel_path
                .strip_prefix(prefix)
                .is_some_and(|rest| rest.starts_with('/'))
            || prefix
                .strip_prefix(parent)
                .is_some_and(|rest| rest.starts_with('/'))
    })
}

pub fn configure_worktree_git(
    ws_dir: &Path,
    fsmonitor: bool,
    sparse_dirs: &[String],
) -> WtResult<()> {
    validate_sparse_dirs(sparse_dirs)?;
    if fsmonitor {
        run(ws_dir, ["config", "extensions.worktreeConfig", "true"])?;
        run(ws_dir, ["config", "--worktree", "core.fsmonitor", "true"])?;
        run(
            ws_dir,
            ["config", "--worktree", "core.untrackedCache", "true"],
        )?;
    }
    if !sparse_dirs.is_empty() {
        let desired: std::collections::BTreeSet<&str> = sparse_dirs
            .iter()
            .map(|dir| dir.trim_end_matches('/'))
            .collect();
        let current_out = git(ws_dir).args(["sparse-checkout", "list"]).output()?;
        let current: std::collections::BTreeSet<String> = if current_out.status.success() {
            String::from_utf8_lossy(&current_out.stdout)
                .lines()
                .map(|line| line.trim().trim_end_matches('/').to_owned())
                .filter(|line| !line.is_empty())
                .collect()
        } else {
            std::collections::BTreeSet::new()
        };
        let current_refs: std::collections::BTreeSet<&str> =
            current.iter().map(String::as_str).collect();
        if current_refs != desired {
            // Never narrow an existing checkout if doing so could delete ignored/untracked
            // files outside the requested cone (e.g. nested `.env` files).
            let others = run(
                ws_dir,
                [
                    "ls-files",
                    "--others",
                    "--ignored",
                    "--exclude-standard",
                    "-z",
                ],
            )?;
            let has_ignored_outside_cone = others
                .split(|byte| *byte == 0)
                .filter(|entry| !entry.is_empty())
                .map(|entry| String::from_utf8_lossy(entry))
                .any(|rel| !path_in_sparse_cone(&rel, sparse_dirs));
            if has_ignored_outside_cone {
                return Err(WtError::structured(
                    StructuredError::new(
                        ErrorCode::DirtyWorktree,
                        "cannot update sparse checkout while ignored files exist outside the requested directories",
                    )
                    .with_fix("move or remove ignored files outside the sparse cone before updating sparse checkout"),
                ));
            }
            let mut set_args = vec![
                OsStr::new("sparse-checkout"),
                OsStr::new("set"),
                OsStr::new("--cone"),
                OsStr::new("--"),
            ];
            for dir in &desired {
                set_args.push(OsStr::new(dir));
            }
            run(ws_dir, set_args)?;
        }
    }
    Ok(())
}

pub fn worktree_remove(repo_root: &Path, wt_path: &Path, force: bool) -> WtResult<()> {
    let path = repo_root.join(wt_path);
    if !force && path.is_dir() {
        let canonical = path.canonicalize()?;
        let entries = worktree_list_porcelain(repo_root)?;
        if entries.iter().skip(1).any(|entry| entry.path == canonical) {
            let output = run(
                &canonical,
                ["ls-files", "--others", "-z", "--", ":(glob)**/.DS_Store"],
            )?;
            for file in output
                .split(|byte| *byte == 0)
                .filter(|field| !field.is_empty())
            {
                match fs::remove_file(canonical.join(path_from_bytes(file))) {
                    Ok(()) => {}
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                    Err(err) => return Err(err.into()),
                }
            }
        }
    }

    let mut args = vec![OsStr::new("worktree"), OsStr::new("remove")];
    if force {
        args.push(OsStr::new("--force"));
    }
    args.extend([OsStr::new("--"), wt_path.as_os_str()]);
    run(repo_root, args)?;
    Ok(())
}

pub fn worktree_prune(repo_root: &Path) -> WtResult<()> {
    run(repo_root, ["worktree", "prune"])?;
    Ok(())
}

pub fn is_dirty(wt_path: &Path) -> WtResult<bool> {
    Ok(!run(
        wt_path,
        ["status", "--porcelain=v1", "-z", "--untracked-files=normal"],
    )?
    .is_empty())
}

pub fn has_dirty_submodules(worktree: &Path) -> WtResult<bool> {
    let status = run(
        worktree,
        [
            "status",
            "--porcelain=v1",
            "--ignore-submodules=none",
            "--untracked-files=normal",
            "--no-renames",
            "-z",
        ],
    )?;
    let changed: HashSet<_> = status
        .split(|byte| *byte == 0)
        .filter_map(|field| field.get(3..).filter(|_| !field.starts_with(b"?? ")))
        .collect();
    if changed.is_empty() {
        return Ok(false);
    }

    let index = run(worktree, ["ls-files", "--stage", "-z"])?;
    Ok(index
        .split(|byte| *byte == 0)
        .filter(|field| field.starts_with(b"160000 "))
        .filter_map(|field| {
            field
                .iter()
                .position(|byte| *byte == b'\t')
                .map(|i| &field[i + 1..])
        })
        .any(|path| changed.contains(path)))
}

pub fn list_ignored_untracked_files(worktree: &Path) -> WtResult<Vec<String>> {
    let status = run(
        worktree,
        [
            "status",
            "--porcelain=v1",
            "--ignored=matching",
            "--untracked-files=normal",
            "--no-renames",
            "-z",
        ],
    )?;
    Ok(status
        .split(|byte| *byte == 0)
        .filter_map(|field| field.strip_prefix(b"!! "))
        .map(|path| String::from_utf8_lossy(path).into_owned())
        .collect())
}

pub fn has_unpushed_commits(wt_path: &Path) -> WtResult<bool> {
    let upstream = git(wt_path)
        .args(["rev-parse", "--verify", "--quiet", "@{upstream}"])
        .output()?;
    let mut args = vec!["rev-list", "--max-count=1", "HEAD", "--not"];
    let upstream_ref = String::from_utf8_lossy(&upstream.stdout);
    if upstream.status.success() {
        args.push(upstream_ref.trim());
    } else {
        args.push("--remotes");
    }
    Ok(!run(wt_path, args)?.is_empty())
}

pub fn has_unique_commits_beyond(repo_root: &Path, branch: &str, base_ref: &str) -> WtResult<bool> {
    let excluded_base = format!("^{base_ref}");
    Ok(!run(
        repo_root,
        [
            "rev-list",
            "--max-count=1",
            "--end-of-options",
            branch,
            &excluded_base,
            "--",
        ],
    )?
    .is_empty())
}

pub fn archive_branch_ref(repo_root: &Path, branch: &str, archive_name: &str) -> WtResult<()> {
    let archive_ref = format!("refs/wt/archive/{archive_name}");
    run(repo_root, ["update-ref", "--", &archive_ref, branch])?;
    Ok(())
}

pub fn delete_branch(repo_root: &Path, branch: &str, force: bool) -> WtResult<()> {
    run(
        repo_root,
        ["branch", if force { "-D" } else { "-d" }, "--", branch],
    )?;
    Ok(())
}

pub fn ensure_info_exclude(common_dir: &Path, entries: &[&str]) -> WtResult<()> {
    if entries
        .iter()
        .any(|entry| entry.is_empty() || entry.contains(['\n', '\r']))
    {
        return Err(error(
            ErrorCode::InvalidArgs,
            "exclude entries must be nonempty single lines",
        ));
    }
    if entries.is_empty() {
        return Ok(());
    }
    let info = common_dir.join("info");
    fs::create_dir_all(&info)?;
    let mut file = OpenOptions::new()
        .create(true)
        .read(true)
        .append(true)
        .open(info.join("exclude"))?;
    let mut contents = Vec::new();
    file.read_to_end(&mut contents)?;
    let mut addition = Vec::new();
    for entry in entries {
        if contents
            .split(|byte| *byte == b'\n')
            .any(|line| line.strip_suffix(b"\r").unwrap_or(line) == entry.as_bytes())
            || addition
                .split(|byte| *byte == b'\n')
                .any(|line| line == entry.as_bytes())
        {
            continue;
        }
        if addition.is_empty() && !contents.is_empty() && !contents.ends_with(b"\n") {
            addition.push(b'\n');
        }
        addition.extend_from_slice(entry.as_bytes());
        addition.push(b'\n');
    }
    file.write_all(&addition)?;
    Ok(())
}

pub fn format_branch_name(slug: &str, hex4: &str) -> String {
    format!("wt/{slug}-{hex4}")
}
