use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fs::{self, File, FileTimes, Metadata, OpenOptions};
use std::io;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};
use wt_core::{CachePruneReport, WtResult};

use super::{default_dep_cache_root, exclude_disposable_dir};
use crate::apfs::{CloneOutcome, clone_path, remove_disposable_path};

const MANIFEST: &str = ".wt-cache-manifest.json";
const MANIFEST_VERSION: u32 = 1;
const LAST_USED: &str = ".wt-last-used";
const STAGE_PREFIX: &str = ".stage-";
const MAX_DISCOVERY_DEPTH: usize = 64;

#[derive(Serialize, Deserialize)]
struct CacheManifest {
    version: u32,
    node_modules: Vec<PathBuf>,
}

// Keep lock files in place so every process takes the lock on the same inode.
#[cfg(unix)]
pub(super) fn lock(root: &Path, key: &str, nonblocking: bool) -> io::Result<Option<File>> {
    use std::os::fd::AsRawFd;

    let file = open_cache_file(&root.join(format!("{key}.lock")))?;
    let flags = libc::LOCK_EX | if nonblocking { libc::LOCK_NB } else { 0 };
    loop {
        if unsafe { libc::flock(file.as_raw_fd(), flags) } == 0 {
            return Ok(Some(file));
        }
        let err = io::Error::last_os_error();
        match err.kind() {
            io::ErrorKind::Interrupted => continue,
            io::ErrorKind::WouldBlock if nonblocking => return Ok(None),
            _ => return Err(err),
        }
    }
}

#[cfg(not(unix))]
pub(super) fn lock(_root: &Path, _key: &str, _nonblocking: bool) -> io::Result<Option<File>> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "dependency cache locking requires flock",
    ))
}

fn open_cache_file(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = options.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "expected a cache file",
        ));
    }
    Ok(file)
}

fn touch_entry(entry: &Path) -> io::Result<()> {
    open_cache_file(&entry.join(LAST_USED))?
        .set_times(FileTimes::new().set_modified(SystemTime::now()))
}

fn read_manifest(entry: &Path, metadata: &Metadata) -> Option<CacheManifest> {
    let path = entry.join(MANIFEST);
    if !metadata.is_dir() || !fs::symlink_metadata(&path).ok()?.is_file() {
        return None;
    }
    let manifest: CacheManifest = serde_json::from_slice(&fs::read(path).ok()?).ok()?;
    if manifest.version != MANIFEST_VERSION || manifest.node_modules.is_empty() {
        return None;
    }
    let mut paths = BTreeSet::new();
    for relative in &manifest.node_modules {
        if relative.file_name() != Some(OsStr::new("node_modules")) || !paths.insert(relative) {
            return None;
        }
        let mut current = entry.to_path_buf();
        let mut parts = relative.components().peekable();
        while let Some(component) = parts.next() {
            let Component::Normal(name) = component else {
                return None;
            };
            if name == ".git" || (name == "node_modules" && parts.peek().is_some()) {
                return None;
            }
            current.push(name);
            if !fs::symlink_metadata(&current).ok()?.is_dir() {
                return None;
            }
        }
    }
    Some(manifest)
}

fn destination_available(root: &Path, relative: &Path) -> io::Result<bool> {
    let mut current = root.to_path_buf();
    let mut parts = relative.components().peekable();
    while let Some(part) = parts.next() {
        current.push(part);
        match fs::symlink_metadata(&current) {
            Ok(metadata) if metadata.is_dir() && parts.peek().is_some() => {}
            Ok(_) => return Ok(false),
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(true),
            Err(err) => return Err(err),
        }
    }
    Ok(false)
}

pub(super) fn restore(entry: &Path, workspace: &Path) -> WtResult<Option<bool>> {
    let Some(metadata) = metadata_if_present(entry)? else {
        return Ok(None);
    };
    let Some(manifest) = read_manifest(entry, &metadata) else {
        remove_disposable_path(entry)?;
        return Ok(None);
    };
    for relative in &manifest.node_modules {
        if !destination_available(workspace, relative)? {
            return Ok(None);
        }
    }

    let mut restored = Vec::new();
    let result = (|| {
        let mut copied = false;
        for relative in &manifest.node_modules {
            let destination = workspace.join(relative);
            fs::create_dir_all(destination.parent().unwrap())?;
            copied |=
                clone_path(&entry.join(relative), &destination)? == CloneOutcome::CopiedCrossVolume;
            exclude_disposable_dir(&destination);
            restored.push(destination);
        }
        touch_entry(entry)?;
        exclude_disposable_dir(entry);
        Ok(Some(copied))
    })();
    if result.is_err() {
        for path in restored {
            let _ = remove_disposable_path(&path);
        }
    }
    result
}

fn discover_node_modules(
    root: &Path,
    relative: &Path,
    cache_root: &Path,
    remaining_depth: usize,
    found: &mut Vec<PathBuf>,
) -> io::Result<()> {
    for child in fs::read_dir(root.join(relative))? {
        let child = child?;
        let name = child.file_name();
        if name == ".git" || child.path() == cache_root || !child.file_type()?.is_dir() {
            continue;
        }
        let path = relative.join(&name);
        if name == "node_modules" {
            found.push(path);
        } else if remaining_depth > 0 {
            discover_node_modules(root, &path, cache_root, remaining_depth - 1, found)?;
        }
    }
    Ok(())
}

pub(super) fn existing_node_modules(root: &Path, workspace: &Path) -> WtResult<Vec<PathBuf>> {
    let workspace = workspace.canonicalize()?;
    let cache_root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    let mut paths = Vec::new();
    discover_node_modules(
        &workspace,
        Path::new(""),
        &cache_root,
        MAX_DISCOVERY_DEPTH,
        &mut paths,
    )?;
    paths.sort_unstable();
    Ok(paths)
}

pub(super) fn populate(
    root: &Path,
    key: &str,
    workspace: &Path,
    pre_existing: &[PathBuf],
) -> WtResult<bool> {
    let entry = root.join(key);
    if entry.is_dir() {
        return Ok(false);
    }
    let workspace = workspace.canonicalize()?;
    let mut paths = Vec::new();
    discover_node_modules(
        &workspace,
        Path::new(""),
        &root.canonicalize()?,
        MAX_DISCOVERY_DEPTH,
        &mut paths,
    )?;
    paths.retain(|path| !pre_existing.iter().any(|existing| existing == path));
    if paths.is_empty() {
        return Ok(false);
    }
    paths.sort_unstable();

    // A stage belongs to the same lock as its final entry, from creation through rename.
    let stage = root.join(format!("{STAGE_PREFIX}{key}"));
    remove_disposable_path(&stage)?;
    fs::create_dir(&stage)?;
    let result = (|| {
        let mut copied = false;
        for relative in &paths {
            let source = workspace.join(relative);
            let destination = stage.join(relative);
            fs::create_dir_all(destination.parent().unwrap())?;
            copied |= clone_path(&source, &destination)? == CloneOutcome::CopiedCrossVolume;
            exclude_disposable_dir(&source);
        }
        let manifest = CacheManifest {
            version: MANIFEST_VERSION,
            node_modules: paths,
        };
        fs::write(stage.join(MANIFEST), serde_json::to_vec(&manifest)?)?;
        touch_entry(&stage)?;
        exclude_disposable_dir(&stage);
        fs::rename(&stage, &entry)?;
        Ok(copied)
    })();
    if result.is_err() {
        let _ = remove_disposable_path(&stage);
    }
    result
}

fn metadata_if_present(path: &Path) -> io::Result<Option<Metadata>> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => Ok(Some(metadata)),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err),
    }
}

fn last_used(path: &Path, metadata: &Metadata) -> io::Result<SystemTime> {
    match metadata_if_present(&path.join(LAST_USED))? {
        Some(marker) if marker.is_file() => marker.modified(),
        _ => metadata.modified(),
    }
}

fn tree_bytes(path: &Path) -> io::Result<u64> {
    let Some(metadata) = metadata_if_present(path)? else {
        return Ok(0);
    };
    if !metadata.is_dir() {
        return Ok(metadata.len());
    }
    let entries = match fs::read_dir(path) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(err) => return Err(err),
    };
    let mut bytes = 0u64;
    for entry in entries {
        bytes = bytes.saturating_add(tree_bytes(&entry?.path())?);
    }
    Ok(bytes)
}

/// Prune idle dependency entries and abandoned staging directories.
/// Byte counts use logical file sizes, including files shared by APFS clones.
pub fn prune_dep_cache(
    cache_root: Option<&Path>,
    max_bytes: u64,
    max_age_days: u64,
) -> WtResult<CachePruneReport> {
    let default_root;
    let root = match cache_root {
        Some(root) => root,
        None => {
            default_root = default_dep_cache_root();
            &default_root
        }
    };
    let mut report = CachePruneReport::default();
    let dirs = match fs::read_dir(root) {
        Ok(dirs) => dirs,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(report),
        Err(err) => return Err(err.into()),
    };
    let now = SystemTime::now();
    let older_than = |time, limit| now.duration_since(time).is_ok_and(|age| age > limit);
    let max_age = Duration::from_secs(max_age_days.saturating_mul(86_400));
    let mut entries = Vec::new();
    let mut total_bytes = 0u64;
    for dir in dirs {
        let dir = dir?;
        let path = dir.path();
        let Some(metadata) = metadata_if_present(&path)?.filter(Metadata::is_dir) else {
            continue;
        };
        let Ok(name) = dir.file_name().into_string() else {
            continue;
        };
        if let Some(key) = name.strip_prefix(STAGE_PREFIX) {
            let stage_is_old = |metadata: &Metadata| {
                Ok::<_, io::Error>(
                    max_age_days == 0
                        || older_than(metadata.modified()?, Duration::from_secs(3600)),
                )
            };
            if stage_is_old(&metadata)?
                && let Some(_lock) = lock(root, key, true)?
                && let Some(metadata) = metadata_if_present(&path)?.filter(Metadata::is_dir)
                && stage_is_old(&metadata)?
            {
                let bytes = tree_bytes(&path)?;
                remove_disposable_path(&path)?;
                report.removed_staging += 1;
                report.reclaimed_bytes = report.reclaimed_bytes.saturating_add(bytes);
            }
        } else if !name.starts_with('.') {
            let timestamp = last_used(&path, &metadata)?;
            let bytes = tree_bytes(&path)?;
            total_bytes = total_bytes.saturating_add(bytes);
            entries.push((timestamp, name, path, bytes));
        }
    }
    entries.sort_unstable();
    for (timestamp, key, path, bytes) in entries {
        if (older_than(timestamp, max_age) || total_bytes > max_bytes)
            && let Some(_lock) = lock(root, &key, true)?
        {
            let Some(metadata) = metadata_if_present(&path)?.filter(Metadata::is_dir) else {
                total_bytes = total_bytes.saturating_sub(bytes);
                continue;
            };
            let current = last_used(&path, &metadata)?;
            if older_than(current, max_age) || (current == timestamp && total_bytes > max_bytes) {
                let reclaimed = tree_bytes(&path)?;
                remove_disposable_path(&path)?;
                total_bytes = total_bytes.saturating_sub(bytes);
                report.removed_entries += 1;
                report.reclaimed_bytes = report.reclaimed_bytes.saturating_add(reclaimed);
            }
        }
    }
    Ok(report)
}
