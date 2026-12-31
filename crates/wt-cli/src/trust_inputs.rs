use std::{
    collections::BTreeSet,
    ffi::{CString, c_char, c_int},
    fs,
    path::{Component, Path, PathBuf},
};

use serde_json::Value;
use wt_core::{
    DependencyAdapterConfig, DependencyStrategy, ErrorCode, WtResult,
    config::{ensure_contained_in_repo, validate_relative_pattern},
};

use crate::error;

type Inputs = Vec<(PathBuf, Option<Vec<u8>>)>;

pub(crate) const DEPENDENCY_INPUTS: [&str; 29] = [
    "package.json",
    ".npmrc",
    ".yarnrc",
    ".yarnrc.yml",
    "pnpm-workspace.yaml",
    ".pnpmfile.cjs",
    "pnpmfile.cjs",
    "bunfig.toml",
    "pyproject.toml",
    "uv.toml",
    "setup.py",
    "setup.cfg",
    "Cargo.toml",
    ".cargo/config",
    ".cargo/config.toml",
    "build.rs",
    "rust-toolchain",
    "rust-toolchain.toml",
    ".node-version",
    ".nvmrc",
    ".python-version",
    "package-lock.json",
    "npm-shrinkwrap.json",
    "pnpm-lock.yaml",
    "yarn.lock",
    "bun.lock",
    "bun.lockb",
    "uv.lock",
    "Cargo.lock",
];

pub(crate) fn extend_dependency_dir(
    root: &Path,
    key: &str,
    adapter: &DependencyAdapterConfig,
    inputs: &mut Inputs,
) -> WtResult<BTreeSet<PathBuf>> {
    let manager = adapter.resolved_manager(key);
    let Some(dir) = adapter.dir.as_deref().filter(|_| {
        adapter.strategy != DependencyStrategy::Skip
            && wt_sys::DetectedPackageManager::ALL
                .iter()
                .any(|pm| pm.name() == Some(manager))
    }) else {
        return Ok(BTreeSet::new());
    };
    let resolved = wt_sys::deps::resolve_dependency_dir(root, dir)?;
    let dir_path = Path::new(dir);
    let mut local = Inputs::new();
    for name in DEPENDENCY_INPUTS.into_iter().chain(adapter.lock.as_deref()) {
        validate_relative_pattern(name)?;
        let name = Path::new(name);
        local.push((name.to_path_buf(), read_input(&resolved, name)?));
    }
    let (manifests, scripts) = extend_within(root, &resolved, dir_path, &mut local)?;
    let mut paths = BTreeSet::new();
    for (name, bytes) in local {
        let path = dir_path.join(name);
        paths.insert(path.clone());
        inputs.push((path, bytes));
    }
    for name in manifests {
        paths.insert(dir_path.join(name));
    }
    for name in scripts {
        let bytes = read_input(root, &name)?;
        paths.insert(name.clone());
        inputs.push((name, bytes));
    }
    Ok(paths)
}

pub(crate) fn workspace_member_manifests(root: &Path) -> WtResult<BTreeSet<PathBuf>> {
    let mut manifests = BTreeSet::new();
    if let Some(bytes) = read_input(root, Path::new("package.json"))?
        && let Ok(package) = serde_json::from_slice::<Value>(&bytes)
    {
        let workspaces = &package["workspaces"];
        if let Some(packages) = workspaces
            .as_array()
            .or_else(|| workspaces["packages"].as_array())
        {
            manifests.extend(members(
                root,
                packages.iter().filter_map(Value::as_str),
                "package.json",
            )?);
        }
    }
    if let Some(source) = read_input(root, Path::new("pnpm-workspace.yaml"))? {
        let patterns = pnpm_patterns(&String::from_utf8_lossy(&source))
            .unwrap_or_else(|_| vec!["**".to_owned()]);
        manifests.extend(members(
            root,
            patterns.iter().map(String::as_str),
            "package.json",
        )?);
    }
    if let Some(source) = read_input(root, Path::new("Cargo.toml"))? {
        let patterns = cargo_patterns(&String::from_utf8_lossy(&source))
            .unwrap_or_else(|_| vec!["**".to_owned()]);
        manifests.extend(members(
            root,
            patterns.iter().map(String::as_str),
            "Cargo.toml",
        )?);
    }
    Ok(manifests)
}

pub(crate) fn extend(root: &Path, inputs: &mut Inputs) -> WtResult<BTreeSet<PathBuf>> {
    let (mut manifests, scripts) = extend_within(root, root, Path::new(""), inputs)?;
    for name in &scripts {
        inputs.push((name.clone(), read_input(root, name)?));
    }
    manifests.extend(scripts);
    Ok(manifests)
}

fn extend_within(
    checkout_root: &Path,
    pkg_root: &Path,
    pkg_prefix: &Path,
    inputs: &mut Inputs,
) -> WtResult<(BTreeSet<PathBuf>, BTreeSet<PathBuf>)> {
    let root_package = contents(inputs, "package.json")
        .map(serde_json::from_slice::<Value>)
        .transpose()?;
    let mut manifests = BTreeSet::new();
    if let Some(package) = &root_package {
        let workspaces = &package["workspaces"];
        if let Some(packages) = workspaces
            .as_array()
            .or_else(|| workspaces["packages"].as_array())
        {
            manifests.extend(members(
                pkg_root,
                packages.iter().filter_map(Value::as_str),
                "package.json",
            )?);
        }
    }
    if let Some(source) = contents(inputs, "pnpm-workspace.yaml") {
        let patterns = pnpm_patterns(&String::from_utf8_lossy(source))
            .unwrap_or_else(|_| vec!["**".to_owned()]);
        manifests.extend(members(
            pkg_root,
            patterns.iter().map(String::as_str),
            "package.json",
        )?);
    }
    if let Some(source) = contents(inputs, "Cargo.toml") {
        let patterns = cargo_patterns(&String::from_utf8_lossy(source))
            .unwrap_or_else(|_| vec!["**".to_owned()]);
        manifests.extend(members(
            pkg_root,
            patterns.iter().map(String::as_str),
            "Cargo.toml",
        )?);
    }
    let mut scripts = BTreeSet::new();
    if let Some(package) = &root_package {
        lifecycle_paths(checkout_root, pkg_prefix, package, &mut scripts)?;
    }
    for name in &manifests {
        let bytes = read_input(pkg_root, name)?;
        if name.ends_with("package.json")
            && let Some(bytes) = &bytes
        {
            let member_dir = pkg_prefix.join(name.parent().unwrap_or(Path::new("")));
            lifecycle_paths(
                checkout_root,
                &member_dir,
                &serde_json::from_slice(bytes)?,
                &mut scripts,
            )?;
        }
        inputs.push((name.clone(), bytes));
    }
    Ok((manifests, scripts))
}

fn contents<'a>(inputs: &'a Inputs, name: &str) -> Option<&'a [u8]> {
    inputs
        .iter()
        .find(|(path, _)| path == Path::new(name))?
        .1
        .as_deref()
}

fn read_input(root: &Path, name: &Path) -> WtResult<Option<Vec<u8>>> {
    match ensure_contained_in_repo(root, name) {
        Ok(path) if path.is_file() => Ok(Some(fs::read(path)?)),
        Ok(_) => Ok(None),
        Err(wt_core::WtError::Io(err)) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err),
    }
}

unsafe extern "C" {
    fn fnmatch(pattern: *const c_char, name: *const c_char, flags: c_int) -> c_int;
}

fn members<'a>(
    root: &Path,
    patterns: impl Iterator<Item = &'a str>,
    manifest: &str,
) -> WtResult<BTreeSet<PathBuf>> {
    let mut paths = BTreeSet::new();
    let mut remaining_entries = 100_000;
    for pattern in patterns {
        // Include negative patterns conservatively. Package managers differ
        // in whether a later positive pattern can include those paths again.
        let pattern = pattern.strip_prefix('!').unwrap_or(pattern);
        for pattern in expand_braces(pattern)? {
            validate_relative_pattern(&pattern)?;
            let parts = pattern
                .split('/')
                .filter(|part| !matches!(*part, "" | "."))
                .collect::<Vec<_>>();
            walk_members(
                root,
                Path::new(""),
                &parts,
                manifest,
                &mut paths,
                &mut remaining_entries,
                0,
            )?;
        }
    }
    paths.remove(Path::new(manifest));
    Ok(paths)
}

fn walk_members(
    root: &Path,
    dir: &Path,
    parts: &[&str],
    manifest: &str,
    paths: &mut BTreeSet<PathBuf>,
    remaining_entries: &mut usize,
    depth: usize,
) -> WtResult<()> {
    if depth >= 64 {
        return Err(error(
            ErrorCode::InvalidArgs,
            "Workspace member glob exceeded its depth limit",
        ));
    }
    let canonical = if dir.as_os_str().is_empty() {
        root.to_path_buf()
    } else {
        match ensure_contained_in_repo(root, dir) {
            Ok(path) if path.is_dir() => path,
            Ok(_) => return Ok(()),
            Err(wt_core::WtError::Io(err)) if err.kind() == std::io::ErrorKind::NotFound => {
                if parts.is_empty() {
                    paths.insert(dir.join(manifest));
                }
                return Ok(());
            }
            Err(err) => return Err(err),
        }
    };
    let Some((&part, rest)) = parts.split_first() else {
        let name = dir.join(manifest);
        if root.join(&name).symlink_metadata().is_ok() {
            paths.insert(name);
        }
        return Ok(());
    };
    if !part.contains(['*', '?', '[']) {
        return walk_members(
            root,
            &dir.join(part),
            rest,
            manifest,
            paths,
            remaining_entries,
            depth + 1,
        );
    }
    if part == "**" {
        walk_members(
            root,
            dir,
            rest,
            manifest,
            paths,
            remaining_entries,
            depth + 1,
        )?;
    }
    let pattern = CString::new(part)
        .map_err(|_| error(ErrorCode::InvalidArgs, "Invalid workspace member glob"))?;
    for entry in fs::read_dir(canonical)? {
        *remaining_entries = remaining_entries.checked_sub(1).ok_or_else(|| {
            error(
                ErrorCode::InvalidArgs,
                "Workspace member glob exceeded its entry limit",
            )
        })?;
        let entry = entry?;
        let kind = entry.file_type()?;
        if !(kind.is_dir() || kind.is_symlink()) {
            continue;
        }
        let name = entry.file_name();
        if matches!(name.to_str(), Some(".git" | ".wt" | "node_modules")) {
            continue;
        }
        let candidate =
            CString::new(name.as_encoded_bytes()).expect("directory names cannot contain NUL");
        if unsafe { fnmatch(pattern.as_ptr(), candidate.as_ptr(), 0) } == 0 {
            let next = if part == "**" { parts } else { rest };
            walk_members(
                root,
                &dir.join(name),
                next,
                manifest,
                paths,
                remaining_entries,
                depth + 1,
            )?;
        }
    }
    Ok(())
}

fn expand_braces(pattern: &str) -> WtResult<Vec<String>> {
    let mut patterns = vec![pattern.to_owned()];
    let mut index = 0;
    while index < patterns.len() {
        let pattern = &patterns[index];
        let Some(start) = pattern.find('{') else {
            index += 1;
            continue;
        };
        let Some(end) = pattern[start + 1..].find('}').map(|end| start + 1 + end) else {
            return Err(error(
                ErrorCode::InvalidArgs,
                "Invalid workspace member glob",
            ));
        };
        let alternatives = pattern[start + 1..end]
            .split(',')
            .map(|part| format!("{}{part}{}", &pattern[..start], &pattern[end + 1..]))
            .collect::<Vec<_>>();
        if patterns.len() + alternatives.len() > 256 {
            return Err(error(
                ErrorCode::InvalidArgs,
                "Too many workspace glob alternatives",
            ));
        }
        patterns.splice(index..=index, alternatives);
    }
    Ok(patterns)
}

fn pnpm_patterns(source: &str) -> WtResult<Vec<String>> {
    let mut lines = source.lines();
    let mut found = false;
    for line in lines.by_ref() {
        if let Some((key, value)) = line.split_once(':')
            && key.trim_end().trim_matches(['\'', '"']) == "packages"
        {
            found = true;
            if value.trim_start().starts_with('[') {
                return quoted_array(value.trim_start());
            }
            if !value.trim().is_empty() && !value.trim_start().starts_with('#') {
                return Err(error(
                    ErrorCode::InvalidArgs,
                    "Unsupported pnpm packages declaration",
                ));
            }
            break;
        }
    }
    if !found {
        return Ok(vec!["**".to_owned()]);
    }
    let mut patterns = Vec::new();
    for line in lines {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if let Some(value) = trimmed.strip_prefix("- ") {
            let value = value.trim_start();
            let value = if value.starts_with(['\'', '"']) {
                quoted_value(value)?.0
            } else {
                value
                    .split(" #")
                    .next()
                    .unwrap_or(value)
                    .trim_end()
                    .to_owned()
            };
            patterns.push(value);
        } else if line.starts_with(char::is_whitespace) {
            return Err(error(
                ErrorCode::InvalidArgs,
                "Unsupported pnpm package pattern",
            ));
        } else {
            break;
        }
    }
    if patterns.is_empty() {
        patterns.push("**".to_owned());
    }
    Ok(patterns)
}

fn cargo_patterns(source: &str) -> WtResult<Vec<String>> {
    let mut workspace = false;
    let mut offset = 0;
    for line in source.split_inclusive('\n') {
        let text = line.trim_start();
        if text.starts_with('[') {
            workspace = text.trim_end().split('#').next().is_some_and(|table| {
                table
                    .trim()
                    .strip_prefix('[')
                    .and_then(|table| table.strip_suffix(']'))
                    .is_some_and(|table| table.trim().trim_matches(['\'', '"']) == "workspace")
            });
        }
        if let Some((key, value)) = text.split_once('=')
            && (workspace && key.trim_end().trim_matches(['\'', '"']) == "members"
                || key.trim_end() == "workspace.members")
        {
            let start = offset + line.len() - value.len();
            return quoted_array(source[start..].trim_start());
        }
        offset += line.len();
    }
    Ok(
        if source.contains("workspace") && source.contains("members") {
            vec!["**".to_owned()]
        } else {
            Vec::new()
        },
    )
}

fn quoted_array(mut source: &str) -> WtResult<Vec<String>> {
    source = source
        .strip_prefix('[')
        .ok_or_else(|| error(ErrorCode::InvalidArgs, "Expected workspace member array"))?;
    let mut values = Vec::new();
    loop {
        source = source.trim_start();
        if source.starts_with(']') {
            return Ok(values);
        }
        if source.starts_with('#') {
            source = source.split_once('\n').map_or("", |(_, rest)| rest);
            continue;
        }
        let (value, rest) = quoted_value(source)?;
        values.push(value);
        source = rest.trim_start();
        if let Some(rest) = source.strip_prefix(',') {
            source = rest;
        } else if !source.starts_with(']') && !source.starts_with('#') {
            return Err(error(
                ErrorCode::InvalidArgs,
                "Invalid workspace member array",
            ));
        }
    }
}

fn quoted_value(source: &str) -> WtResult<(String, &str)> {
    let quote = source.chars().next().filter(|c| matches!(c, '\'' | '"'));
    if let Some(quote) = quote {
        let mut escaped = false;
        for (index, ch) in source.char_indices().skip(1) {
            if !escaped && ch == quote {
                let word = &source[1..index];
                let value = if quote == '"' && word.contains('\\') {
                    serde_json::from_str(&source[..=index])?
                } else {
                    word.to_owned()
                };
                return Ok((value, &source[index + 1..]));
            }
            escaped = !escaped && quote == '"' && ch == '\\';
        }
    }
    Err(error(
        ErrorCode::InvalidArgs,
        "Expected a quoted workspace pattern",
    ))
}

fn resolve_relative_dir(base: &Path, target: &str) -> Option<PathBuf> {
    let mut next = base.to_path_buf();
    for component in Path::new(target).components() {
        match component {
            Component::Normal(part) => next.push(part),
            Component::CurDir => {}
            Component::ParentDir if next.pop() => {}
            _ => return None,
        }
    }
    Some(next)
}

fn split_shell_segments(source: &str) -> Vec<String> {
    let mut segments = Vec::new();
    let mut current = String::new();
    let mut quote = None;
    let mut chars = source.chars().peekable();
    while let Some(ch) = chars.next() {
        if quote == Some(ch) {
            quote = None;
            current.push(ch);
        } else if ch == '\\' && quote != Some('\'') {
            current.push(ch);
            if let Some(next) = chars.next() {
                current.push(next);
            }
        } else if quote.is_some() {
            current.push(ch);
        } else if matches!(ch, '\'' | '"') {
            quote = Some(ch);
            current.push(ch);
        } else if matches!(ch, ';' | '\n') {
            if !current.trim().is_empty() {
                segments.push(std::mem::take(&mut current));
            }
        } else if (ch == '&' || ch == '|') && chars.peek() == Some(&ch) {
            chars.next();
            if !current.trim().is_empty() {
                segments.push(std::mem::take(&mut current));
            }
        } else {
            current.push(ch);
        }
    }
    if !current.trim().is_empty() {
        segments.push(current);
    }
    segments
}

const MAX_CANDIDATE_DIRS: usize = 64;

fn lifecycle_paths(
    root: &Path,
    package_dir: &Path,
    package: &Value,
    paths: &mut BTreeSet<PathBuf>,
) -> WtResult<()> {
    for hook in ["preinstall", "install", "postinstall", "prepare"] {
        let Some(command) = package["scripts"][hook].as_str() else {
            continue;
        };
        let mut candidate_dirs = BTreeSet::from([package_dir.to_path_buf()]);
        for segment in split_shell_segments(command) {
            let words = shell_words(&segment);
            if words.first().map(String::as_str) == Some("cd") {
                if let Some(target) = words.get(1) {
                    let mut next_dirs = Vec::new();
                    for dir in &candidate_dirs {
                        let Some(next_dir) = resolve_relative_dir(dir, target) else {
                            continue;
                        };
                        if root.join(&next_dir).symlink_metadata().is_ok() {
                            if ensure_contained_in_repo(root, &next_dir)?.is_dir() {
                                next_dirs.push(next_dir);
                            }
                        } else {
                            next_dirs.push(next_dir);
                        }
                    }
                    for dir in next_dirs {
                        if candidate_dirs.len() >= MAX_CANDIDATE_DIRS
                            && !candidate_dirs.contains(&dir)
                        {
                            return Err(error(
                                ErrorCode::UntrustedConfig,
                                "Lifecycle script exceeds tracked directory limit",
                            ));
                        }
                        candidate_dirs.insert(dir);
                    }
                }
                continue;
            }
            let nested = words
                .iter()
                .filter(|word| word.contains(char::is_whitespace))
                .flat_map(|word| shell_words(word));
            for word in words.iter().cloned().chain(nested) {
                let word = word
                    .rsplit_once('=')
                    .map_or(word.as_str(), |(_, value)| value);
                let word = word
                    .strip_prefix("$PWD/")
                    .or_else(|| word.strip_prefix("${PWD}/"))
                    .unwrap_or(word);
                if word.is_empty() {
                    continue;
                }
                for base in &candidate_dirs {
                    let candidate = if Path::new(word).is_absolute() {
                        let Ok(relative) = Path::new(word).strip_prefix(root.join(base)) else {
                            continue;
                        };
                        relative.to_str().unwrap_or_default()
                    } else {
                        word
                    };
                    let Some(name) = resolve_relative_dir(base, candidate) else {
                        continue;
                    };
                    if root.join(&name).symlink_metadata().is_ok() {
                        let path = ensure_contained_in_repo(root, &name)?;
                        if path.is_file() {
                            paths.insert(name);
                        }
                    }
                }
            }
        }
    }
    Ok(())
}

fn shell_words(source: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut word = String::new();
    let mut quote = None;
    let mut chars = source.chars();
    while let Some(ch) = chars.next() {
        if quote == Some(ch) {
            quote = None;
        } else if ch == '\\' && quote != Some('\'') {
            word.extend(chars.next());
        } else if quote.is_some() {
            word.push(ch);
        } else if matches!(ch, '\'' | '"') {
            quote = Some(ch);
        } else if ch.is_whitespace() || matches!(ch, ';' | '|' | '&' | '(' | ')' | '<' | '>') {
            if !word.is_empty() {
                words.push(std::mem::take(&mut word));
            }
        } else {
            word.push(ch);
        }
    }
    if !word.is_empty() {
        words.push(word);
    }
    words
}
