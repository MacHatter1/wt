use std::{
    collections::BTreeMap,
    fs::{self, OpenOptions},
    io::{ErrorKind, Write},
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    time::Duration,
};

use serde_json::{Value, json};
use wt_core::{
    CachePruneReport, ErrorCode, HookInstallMeta, StructuredError, TrustScope, WorkspaceRecord,
    WorktreeConfig, WtError, WtResult,
};
use wt_exec::ProvisionLock;
use wt_sys::DiskReport;

use crate::{
    Finish, error, git, git_command, path_or_cwd, shell_quote,
    workspace::{self, Recipe, Repo},
};

const POINTER: &str = "Use `wt inspect --json` for workspace state and `wt run --json -- <command>` for verification.";
const HOOK_MARKER: &str = "# wt managed post-checkout";
const HOOK_VERSION: &str = "# wt post-checkout version 2";

pub fn init(hooks: bool, agents: bool) -> WtResult<Value> {
    let repo = Repo::discover(&path_or_cwd(None)?)?;
    let _lock = repo.lock()?;
    let config = repo.root.join(".worktree.toml");
    let generated = match OpenOptions::new().write(true).create_new(true).open(config) {
        Ok(mut file) => {
            writeln!(file, "# wt workspace configuration")?;
            write_dependency_defaults(&repo.root, &mut file)?;
            true
        }
        Err(err) if err.kind() == ErrorKind::AlreadyExists => false,
        Err(err) => return Err(err.into()),
    };
    if generated && !repo.root.join(".worktreeinclude").exists() {
        let recipe = Recipe::load(&repo, &repo.root)?;
        if let Some(hash) = recipe.hash(TrustScope::Exec) {
            wt_store::trust::grant_scope(&repo.store, &repo.root, hash, TrustScope::Exec)?;
        }
    }
    wt_sys::ensure_info_exclude(&repo.common, &[".env.wt", ".wt/"])?;
    if hooks {
        install_hook(&repo)?;
    }
    if agents {
        let existing = workspace::local_path(&repo.root, "AGENTS.md")?
            .map(fs::read_to_string)
            .transpose()?;
        if !existing
            .as_deref()
            .is_some_and(|body| body.lines().any(|line| line == POINTER))
        {
            let mut file = OpenOptions::new()
                .append(true)
                .create(true)
                .open(repo.root.join("AGENTS.md"))?;
            if existing.is_some() {
                writeln!(file)?;
            }
            writeln!(file, "{POINTER}")?;
        }
    }
    Ok(json!({ "generated": generated, "hooks": hooks, "agents": agents }))
}

fn write_dependency_defaults(root: &Path, file: &mut fs::File) -> WtResult<()> {
    use wt_sys::DetectedPackageManager;

    let has_lock = |dir: &Path, pm: DetectedPackageManager| {
        pm.lockfiles().iter().any(|name| dir.join(name).is_file())
    };
    let mut dirs = Vec::new();
    if !DetectedPackageManager::ALL
        .into_iter()
        .any(|pm| has_lock(root, pm))
    {
        for entry in fs::read_dir(root)? {
            let entry = entry?;
            let name = entry.file_name();
            if let Some(name) = name.to_str()
                && !name.starts_with('.')
                && name != "node_modules"
                && entry.file_type()?.is_dir()
            {
                dirs.push(name.to_owned());
            }
        }
        dirs.sort();
    }
    for pm in DetectedPackageManager::ALL {
        let manager = pm.name().expect("known manager");
        writeln!(file, "\n[deps.{manager}]\nstrategy = \"skip\"")?;
        if let Some(dir) = dirs.iter().find(|dir| has_lock(&root.join(dir), pm)) {
            writeln!(file, "dir = {}", serde_json::to_string(dir)?)?;
        }
    }
    Ok(())
}

fn configured_hooks_path(repo: &Repo, option: &str) -> WtResult<Option<String>> {
    let configured = git_command(&repo.root)
        .args(["config", option, "--get", "core.hooksPath"])
        .output()?;
    if configured.status.success() {
        let path = String::from_utf8_lossy(&configured.stdout);
        Ok(Some(path.strip_suffix('\n').unwrap_or(&path).to_owned()))
    } else if configured.status.code() == Some(1) {
        Ok(None)
    } else {
        Err(error(
            ErrorCode::GitFailed,
            "Could not resolve core.hooksPath",
        ))
    }
}

fn configured_hooks_dir(repo: &Repo) -> WtResult<Option<PathBuf>> {
    Ok(configured_hooks_path(repo, "--path")?.map(PathBuf::from))
}

fn hooks_dir(repo: &Repo) -> WtResult<PathBuf> {
    Ok(configured_hooks_dir(repo)?
        .map_or_else(|| repo.common.join("hooks"), |dir| repo.root.join(dir)))
}

fn resolve_hook_dir(path: &Path) -> WtResult<PathBuf> {
    if let Ok(dir) = path.canonicalize() {
        return Ok(dir);
    }
    if let Ok(target) = fs::read_link(path) {
        return Err(error(
            ErrorCode::InvalidArgs,
            format!("Unresolvable hooks directory: {}", target.display()),
        ));
    }
    let parent = path
        .parent()
        .ok_or_else(|| error(ErrorCode::InvalidArgs, "Unresolvable hooks directory"))?;
    let dir = resolve_hook_dir(parent)?;
    if path.ends_with("..") {
        return Ok(dir.parent().unwrap_or(&dir).to_path_buf());
    }
    Ok(path.file_name().map_or(dir.clone(), |name| dir.join(name)))
}

fn set_hooks_dir(repo: &Repo, dir: &Path) -> WtResult<()> {
    git(
        &repo.root,
        &[
            "config",
            "--local",
            "core.hooksPath",
            dir.to_str().ok_or_else(|| {
                error(ErrorCode::InvalidArgs, "Hook directory must be valid UTF-8")
            })?,
        ],
    )?;
    Ok(())
}

fn install_hook(repo: &Repo) -> WtResult<()> {
    let configured = configured_hooks_dir(repo)?;
    let dir = resolve_hook_dir(
        &configured
            .as_ref()
            .map_or_else(|| repo.common.join("hooks"), |dir| repo.root.join(dir)),
    )?;
    let wrapper = repo.common.join("wt/hooks");
    let marker = wrapper.join(".wt-original-hooks-path");
    let meta = repo.store.get_hook_install_meta(&repo.id())?;
    if dir == wrapper && marker.is_file() {
        let original = PathBuf::from(fs::read_to_string(marker)?);
        if meta.is_none() {
            let previous = original.to_string_lossy().into_owned();
            repo.store.set_hook_install_meta(
                &repo.id(),
                &HookInstallMeta {
                    mode: "wrapper".into(),
                    prev_local_hooks_path: Some(previous.clone()),
                    prev_effective_hooks_path: Some(previous),
                    wrapper_dir: Some(wrapper.clone()),
                    backup_post_checkout: None,
                },
            )?;
        }
        return install_external_hooks(repo, &wrapper, &original);
    }
    let external = !dir.starts_with(&repo.common);
    let path = dir.join("post-checkout");
    let original = dir.join("post-checkout.wt-original");
    let existing = if !external && path.symlink_metadata().is_ok_and(|info| info.is_file()) {
        fs::read_to_string(&path).unwrap_or_default()
    } else {
        String::new()
    };
    let managed = existing.lines().any(|line| line == HOOK_MARKER);
    if !external
        && !managed
        && path.symlink_metadata().is_ok()
        && original.symlink_metadata().is_ok()
    {
        return Err(error(
            ErrorCode::InvalidArgs,
            "Existing post-checkout.wt-original prevents installing the hook",
        ));
    }
    if meta.is_none() {
        repo.store.set_hook_install_meta(
            &repo.id(),
            &HookInstallMeta {
                mode: if external { "wrapper" } else { "direct" }.into(),
                prev_local_hooks_path: configured_hooks_path(repo, "--local")?,
                prev_effective_hooks_path: configured
                    .as_ref()
                    .map(|path| path.to_string_lossy().into_owned()),
                wrapper_dir: external.then(|| wrapper.clone()),
                backup_post_checkout: (!external
                    && if managed {
                        original.symlink_metadata().is_ok()
                    } else {
                        path.symlink_metadata().is_ok()
                    })
                .then(|| original.clone()),
            },
        )?;
    }
    if external {
        if resolve_hook_dir(&wrapper)? != wrapper {
            return Err(error(
                ErrorCode::PathEscape,
                "Unsafe wrapper hooks directory",
            ));
        }
        install_external_hooks(
            repo,
            &wrapper,
            configured
                .as_deref()
                .expect("external hooks path is configured"),
        )?;
        return set_hooks_dir(repo, &wrapper);
    }
    fs::create_dir_all(&dir)?;
    // Relative hooks paths are evaluated in each checkout.
    if configured.is_some_and(|path| path.is_relative()) {
        set_hooks_dir(repo, &dir)?;
    }
    let adopt = hook_adoption()?;
    let script = format!(
        r#"#!/bin/sh
{HOOK_MARKER}
{HOOK_VERSION}
status=0
if [ -x "$0.wt-original" ]; then
    case "$(sed -n '2p' "$0.wt-original")" in
        '. "$(dirname "$0")/h"')
            /bin/sh -c '. "$0.wt-original"' "$0" "$@" || status=$?
            ;;
        *)
            "$0.wt-original" "$@" || status=$?
            ;;
    esac
fi
{adopt}exit "$status"
"#
    );
    let temp = dir.join(format!(".post-checkout-wt-{}", std::process::id()));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o755)
        .open(&temp)?;
    let result = (|| -> WtResult<()> {
        file.write_all(script.as_bytes())?;
        file.set_permissions(fs::Permissions::from_mode(0o755))?;
        if !managed && path.symlink_metadata().is_ok() {
            fs::rename(&path, &original)?;
            if let Err(err) = fs::rename(&temp, &path) {
                let _ = fs::rename(&original, &path);
                return Err(err.into());
            }
        } else {
            fs::rename(&temp, &path)?;
        }
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(temp);
    }
    result
}

fn hook_adoption() -> WtResult<String> {
    let exe = shell_quote(&std::env::current_exe()?.to_string_lossy());
    Ok(format!(
        r#"(
if [ "${{WT_IN_HOOK:-}}" = 1 ]; then
    exit 0
fi
export WT_IN_HOOK=1
unset GIT_DIR GIT_INDEX_FILE GIT_WORK_TREE GIT_COMMON_DIR
case "${{1:-}}" in
    ''|*[!0]*) ;;
    *)
        if [ "${{3:-}}" = 1 ]; then
            {exe} adopt --from-hook </dev/null >/dev/null 2>&1 || :
        fi
        ;;
esac
)
"#
    ))
}

const STANDARD_GIT_HOOKS: &[&str] = &[
    "applypatch-msg",
    "pre-applypatch",
    "post-applypatch",
    "pre-commit",
    "pre-merge-commit",
    "prepare-commit-msg",
    "commit-msg",
    "post-commit",
    "pre-rebase",
    "post-checkout",
    "post-merge",
    "pre-push",
    "pre-receive",
    "update",
    "proc-receive",
    "post-receive",
    "post-update",
    "reference-transaction",
    // Intentionally omit `push-to-checkout` unless present in the original hooks dir:
    // an existing no-op `push-to-checkout` hook suppresses Git's built-in
    // `receive.denyCurrentBranch=updateInstead` working-tree update.
    "pre-auto-gc",
    "post-rewrite",
    "sendemail-validate",
    "fsmonitor-watchman",
    "p4-changelist",
    "p4-prepare-changelist",
    "p4-post-changelist",
    "p4-pre-submit",
    "post-index-change",
];

fn install_external_hooks(repo: &Repo, wrapper: &Path, original: &Path) -> WtResult<()> {
    let main = repo.root.join(original);
    let mut names: std::collections::BTreeSet<String> = STANDARD_GIT_HOOKS
        .iter()
        .map(|name| (*name).to_owned())
        .collect();
    match fs::read_dir(&main) {
        Ok(entries) => {
            for entry in entries {
                let entry = entry?;
                let Ok(name) = entry.file_name().into_string() else {
                    continue;
                };
                if !name.starts_with('.')
                    && fs::metadata(entry.path()).is_ok_and(|metadata| {
                        metadata.is_file() && metadata.permissions().mode() & 0o111 != 0
                    })
                {
                    names.insert(name);
                }
            }
        }
        Err(err) if err.kind() == ErrorKind::NotFound => {}
        Err(err) => return Err(err.into()),
    }

    fs::create_dir_all(wrapper)?;
    for entry in fs::read_dir(wrapper)? {
        let entry = entry?;
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        if name.starts_with('.') || names.contains(&name) {
            continue;
        }
        let path = entry.path();
        let local = if original.is_absolute() {
            original.join(&name)
        } else {
            Path::new(".").join(original).join(&name)
        };
        let legacy_exact = format!(
            "#!/bin/sh\nhook={}\nif [ ! -f \"$hook\" ] || [ ! -x \"$hook\" ]; then\n    hook={}\nfi\nif [ -f \"$hook\" ] && [ -x \"$hook\" ]; then\n    exec \"$hook\" \"$@\"\nfi\n",
            shell_quote(&local.to_string_lossy()),
            shell_quote(&main.join(&name).to_string_lossy()),
        );
        if fs::symlink_metadata(&path).is_ok_and(|meta| meta.file_type().is_file())
            && fs::read_to_string(&path).is_ok_and(|body| {
                body.contains("# wt managed hook")
                    || body.contains(HOOK_MARKER)
                    || body == legacy_exact
            })
        {
            fs::remove_file(&path)?;
        }
    }
    for name in &names {
        let local = if original.is_absolute() {
            original.join(name)
        } else {
            Path::new(".").join(original).join(name)
        };
        let local = shell_quote(&local.to_string_lossy());
        let fallback = shell_quote(&main.join(name).to_string_lossy());
        let mut script = format!(
            r#"#!/bin/sh
# wt managed hook
hook={local}
if [ ! -f "$hook" ] || [ ! -x "$hook" ]; then
    hook={fallback}
fi
"#
        );
        if name == "post-checkout" {
            script.push_str(&format!(
                r#"{HOOK_MARKER}
status=0
if [ -f "$hook" ] && [ -x "$hook" ]; then
    "$hook" "$@" || status=$?
fi
{}exit "$status"
"#,
                hook_adoption()?
            ));
        } else {
            script.push_str(
                r#"if [ -f "$hook" ] && [ -x "$hook" ]; then
    exec "$hook" "$@"
fi
"#,
            );
        }
        let path = wrapper.join(name);
        if fs::read_to_string(&path).is_ok_and(|current| current == script)
            && fs::metadata(&path).is_ok_and(|meta| meta.permissions().mode() & 0o111 != 0)
        {
            continue;
        }
        wt_store::atomic_write(&path, script.as_bytes())?;
        fs::set_permissions(path, fs::Permissions::from_mode(0o755))?;
    }
    let marker = wrapper.join(".wt-original-hooks-path");
    if !fs::read_to_string(&marker).is_ok_and(|path| Path::new(&path) == original) {
        wt_store::atomic_write(&marker, original.to_string_lossy().as_bytes())?;
    }
    Ok(())
}

pub fn deinit(hooks: bool, agents: bool) -> WtResult<Value> {
    let repo = Repo::discover(&path_or_cwd(None)?)?;
    let _lock = repo.lock()?;
    let mut removed_hooks = false;
    if hooks && let Some(meta) = repo.store.get_hook_install_meta(&repo.id())? {
        uninstall_hook(&repo, &meta)?;
        repo.store.clear_hook_install_meta(&repo.id())?;
        removed_hooks = true;
    }
    let removed_agents = agents && remove_agent_pointer(&repo.root)?;
    Ok(json!({ "hooks": removed_hooks, "agents": removed_agents }))
}

fn uninstall_hook(repo: &Repo, meta: &HookInstallMeta) -> WtResult<()> {
    if let Some(wrapper) = &meta.wrapper_dir {
        if wrapper != &repo.common.join("wt/hooks") || resolve_hook_dir(wrapper)? != *wrapper {
            return Err(error(
                ErrorCode::PathEscape,
                "Unsafe wrapper hooks directory",
            ));
        }
        match fs::read_dir(wrapper) {
            Ok(entries) => {
                for entry in entries {
                    let entry = entry?;
                    if entry.file_type()?.is_file()
                        && (entry.file_name() == ".wt-original-hooks-path"
                            || fs::read_to_string(entry.path()).is_ok_and(|body| {
                                body.lines()
                                    .any(|line| line == "# wt managed hook" || line == HOOK_MARKER)
                            }))
                    {
                        fs::remove_file(entry.path())?;
                    }
                }
                match fs::remove_dir(wrapper) {
                    Ok(()) => {}
                    Err(err) if err.kind() == ErrorKind::DirectoryNotEmpty => {}
                    Err(err) => return Err(err.into()),
                }
            }
            Err(err) if err.kind() == ErrorKind::NotFound => {}
            Err(err) => return Err(err.into()),
        }
    } else {
        let dir = meta
            .prev_effective_hooks_path
            .as_ref()
            .map_or_else(|| repo.common.join("hooks"), |path| repo.root.join(path));
        let dir = resolve_hook_dir(&dir)?;
        if !dir.starts_with(&repo.common) {
            return Err(error(
                ErrorCode::PathEscape,
                "Hook directory escapes Git's common directory",
            ));
        }
        let path = dir.join("post-checkout");
        let managed = path.symlink_metadata().is_ok_and(|info| info.is_file())
            && fs::read_to_string(&path)
                .is_ok_and(|body| body.lines().any(|line| line == HOOK_MARKER));
        if let Some(backup) = &meta.backup_post_checkout {
            if backup != &dir.join("post-checkout.wt-original") {
                return Err(error(
                    ErrorCode::PathEscape,
                    "Unsafe post-checkout backup path",
                ));
            }
            if backup.symlink_metadata().is_ok() {
                if !managed && path.symlink_metadata().is_ok() {
                    return Err(error(
                        ErrorCode::InvalidArgs,
                        "post-checkout was replaced after wt init",
                    ));
                }
                fs::rename(backup, &path)?;
            } else if managed {
                return Err(error(
                    ErrorCode::InvalidArgs,
                    "Missing original post-checkout backup",
                ));
            }
        } else if managed {
            fs::remove_file(path)?;
        }
    }
    let current_local = configured_hooks_path(repo, "--local")?;
    let expected_local = meta
        .wrapper_dir
        .as_ref()
        .map(|path| path.to_string_lossy().into_owned())
        .or_else(|| {
            meta.prev_effective_hooks_path.as_ref().and_then(|path| {
                let candidate = Path::new(path);
                if candidate.is_absolute() {
                    Some(path.clone())
                } else {
                    resolve_hook_dir(&repo.root.join(candidate))
                        .ok()
                        .map(|resolved| resolved.to_string_lossy().into_owned())
                }
            })
        });
    let hooks_path_still_managed = current_local == expected_local;
    if hooks_path_still_managed {
        if let Some(path) = &meta.prev_local_hooks_path {
            set_hooks_dir(repo, Path::new(path))?;
        } else {
            let output = git_command(&repo.root)
                .args(["config", "--local", "--unset-all", "core.hooksPath"])
                .output()?;
            if !output.status.success() && output.status.code() != Some(5) {
                return Err(error(
                    ErrorCode::GitFailed,
                    "Could not unset local core.hooksPath",
                ));
            }
        }
    }
    Ok(())
}

fn remove_agent_pointer(root: &Path) -> WtResult<bool> {
    let Some(path) = workspace::local_path(root, "AGENTS.md")? else {
        return Ok(false);
    };
    let body = fs::read_to_string(&path)?;
    let Some((offset, end)) = body.match_indices(POINTER).find_map(|(offset, _)| {
        let end = offset + POINTER.len();
        let before = &body[..offset];
        let after = &body[end..];
        ((before.is_empty() || before.ends_with('\n'))
            && (after.is_empty() || after.starts_with('\n')))
        .then_some((offset, end + usize::from(after.starts_with('\n'))))
    }) else {
        return Ok(false);
    };
    if offset == 0 && end == body.len() {
        fs::remove_file(path)?;
    } else {
        let start = if offset > 0 && end == body.len() {
            offset - 1
        } else {
            offset
        };
        let mut body = body;
        body.replace_range(start..end, "");
        wt_store::atomic_write(&path, body.as_bytes())?;
    }
    Ok(true)
}

pub fn trust(secrets: bool, exec: bool) -> WtResult<Value> {
    if !secrets && !exec {
        return Err(error(
            ErrorCode::InvalidArgs,
            "Select --secrets, --exec, or --all",
        ));
    }
    let cwd = path_or_cwd(None)?;
    let path = wt_sys::repo_root(&cwd)?.canonicalize()?;
    let repo = Repo::discover(&path)?;
    let _lock = repo.lock()?;
    let recipe = Recipe::load(&repo, &path)?;
    if secrets {
        recipe.validate_clone_sources(&repo)?;
    }
    let scopes = [
        secrets.then_some(TrustScope::Secrets),
        exec.then_some(TrustScope::Exec),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>();
    for &scope in &scopes {
        let hash = recipe.hash(scope).ok_or_else(|| {
            error(
                ErrorCode::InvalidArgs,
                "Run wt init to create configuration first",
            )
        })?;
        wt_store::trust::grant_scope(&repo.store, &path, hash, scope)?;
    }
    Ok(json!({ "granted": scopes }))
}

pub fn untrust(secrets: bool, exec: bool, all: bool) -> WtResult<Value> {
    let path = wt_sys::repo_root(&path_or_cwd(None)?)?.canonicalize()?;
    let repo = Repo::discover(&path)?;
    let _lock = repo.lock()?;
    let revoked = match (secrets || all, exec || all) {
        (true, true) => repo.store.untrust(&path.to_string_lossy(), None)?,
        (true, false) => repo
            .store
            .untrust(&path.to_string_lossy(), Some(TrustScope::Secrets))?,
        (false, true) => repo
            .store
            .untrust(&path.to_string_lossy(), Some(TrustScope::Exec))?,
        (false, false) => {
            return Err(error(
                ErrorCode::InvalidArgs,
                "Select --secrets, --exec, or --all",
            ));
        }
    };
    Ok(json!({ "revoked": revoked }))
}

pub fn list() -> WtResult<Value> {
    let repo = Repo::discover(&path_or_cwd(None)?)?;
    let records = repo
        .store
        .list_workspaces_for_repo(&repo.id())?
        .into_iter()
        .map(|record| (record.path.clone(), record))
        .collect::<BTreeMap<_, _>>();
    let rows = wt_sys::worktree_list_porcelain(&repo.root)?.into_iter().map(|entry| {
        let record = records.get(&entry.path)
            .or_else(|| records.get(&workspace::canonical_worktree_path(&entry.path)));
        let path = record.map_or(entry.path.as_path(), |record| record.path.as_path());
        let (ports, services) = if let Some(record) = record {
            (wt_store::get_ports(&repo.store, &record.id)?, workspace::services(&repo.store, &record.id)?)
        } else {
            (BTreeMap::new(), Vec::new())
        };
        Ok(json!({
            "id": record.map(|record| &record.id),
            "path": path.to_string_lossy(),
            "branch": entry.branch.as_deref().map(|branch| branch.strip_prefix("refs/heads/").unwrap_or(branch)),
            "status": record.map(|record| record.status),
            "deps": record.map(|record| record.deps),
            "ports": ports,
            "services": services,
            "locked": entry.locked,
        }))
    }).collect::<WtResult<Vec<_>>>()?;
    Ok(json!(rows))
}

pub fn list_human(rows: &Value) -> Value {
    let summary = rows
        .as_array()
        .into_iter()
        .flatten()
        .map(|row| {
            let id = row["id"].as_str().unwrap_or("-");
            let branch = row["branch"].as_str().unwrap_or("(detached)");
            let status = row["status"].as_str().unwrap_or("unmanaged");
            let deps = row["deps"].as_str().unwrap_or("-");
            let path = row["path"].as_str().unwrap_or_default();
            let locked = if row["locked"] == true {
                " [locked]"
            } else {
                ""
            };
            let ports = row["ports"]
                .as_object()
                .into_iter()
                .flatten()
                .map(|(name, port)| format!("{name}={port}"))
                .collect::<Vec<_>>();
            let services = row["services"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|service| {
                    let name = service["name"].as_str().unwrap_or_default();
                    if service["healthy"] == true {
                        format!("{name}=healthy")
                    } else {
                        format!("{name}=unhealthy")
                    }
                })
                .collect::<Vec<_>>();
            format!(
                "{id}  {branch}  {status} ({deps})  {path}{locked}{}{}",
                if ports.is_empty() {
                    String::new()
                } else {
                    format!("  ports {}", ports.join(", "))
                },
                if services.is_empty() {
                    String::new()
                } else {
                    format!("  services {}", services.join(", "))
                },
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    Value::String(summary)
}

pub fn finish(args: &Finish) -> WtResult<Value> {
    if args.land == args.discard
        || (args.land && args.delete_volumes)
        || (args.discard && args.branch.is_some())
    {
        return Err(error(
            ErrorCode::InvalidArgs,
            "Select --land [--branch NAME] or --discard [--delete-volumes], with optional --force",
        ));
    }
    let (repo, record) = workspace::locate(args.workspace.as_deref())?;
    if record.path == repo.root {
        return Err(error(
            ErrorCode::InvalidArgs,
            "Cannot remove the main checkout",
        ));
    }
    let _provision = ProvisionLock::wait_timeout(&record.path, Duration::from_secs(120))?;
    let path = &record.path;
    let record = repo
        .store
        .get_workspace(&record.id)?
        .ok_or_else(|| error(ErrorCode::WorkspaceNotFound, "Worktree has been removed"))?;
    ensure_unlocked(&repo, path)?;
    let current_branch = git(path, &["symbolic-ref", "--short", "--quiet", "HEAD"]).ok();
    let owned_branch = repo.store.owned_branch(&record.id)?;
    let owns_current = owned_branch.is_some() && owned_branch == current_branch;
    if !args.force {
        ensure_clean(path)?;
        if args.discard
            && wt_sys::has_unpushed_commits(path)?
            && (!owns_current || wt_sys::has_unique_commits_beyond(path, "HEAD", &record.base_ref)?)
        {
            return Err(error(
                ErrorCode::UnpushedCommits,
                "Worktree has unpushed commits",
            ));
        }
    }
    let head = git(path, &["rev-parse", "HEAD"])?;
    let recipe = Recipe::load(&repo, path)?;
    if recipe.teardown.is_some() {
        recipe.check_scope(&repo, TrustScope::Exec)?;
    }
    let landed = if args.land {
        let branch = args
            .branch
            .as_ref()
            .or(current_branch.as_ref())
            .ok_or_else(|| {
                error(
                    ErrorCode::InvalidArgs,
                    "A detached worktree requires --branch to land",
                )
            })?;
        if branch.starts_with('-') {
            return Err(error(ErrorCode::InvalidArgs, "Invalid branch name"));
        }
        let target = format!("refs/heads/{branch}");
        git(&repo.root, &["check-ref-format", &target])?;
        if git(&repo.root, &["rev-parse", "--verify", &target])
            .is_ok_and(|existing| existing != head)
        {
            return Err(error(
                ErrorCode::InvalidArgs,
                "Land branch already points to a different commit",
            ));
        }
        Some(branch)
    } else {
        None
    };
    let current = Recipe::load(&repo, path)?;
    if current.hash(TrustScope::Exec) != recipe.hash(TrustScope::Exec) {
        return Err(error(
            ErrorCode::UntrustedConfig,
            "Teardown inputs changed during finish",
        ));
    }
    let recipe = current;
    if let Some(script) = &recipe.teardown {
        recipe.check_scope(&repo, TrustScope::Exec)?;
        workspace::run_setup(
            &recipe,
            path,
            &shell_quote(&script.to_string_lossy()),
            "teardown",
        )?;
    }
    stop_runtime(&repo, &record, args.delete_volumes)?;
    let _repo_lock = repo.lock()?;
    ensure_unlocked(&repo, path)?;
    let final_head = git(path, &["rev-parse", "HEAD"])?;
    if !args.force {
        ensure_clean(path)?;
        if final_head != head {
            return Err(error(
                ErrorCode::UnpushedCommits,
                "HEAD changed during teardown",
            ));
        }
    }
    let archive = if args.discard {
        wt_sys::archive_branch_ref(&repo.root, &final_head, &record.id)?;
        Some(format!("refs/wt/archive/{}", record.id))
    } else {
        let branch = landed.expect("land branch was validated");
        let target = format!("refs/heads/{branch}");
        if git(&repo.root, &["rev-parse", "--verify", &target])
            .as_deref()
            .ok()
            != Some(final_head.as_str())
        {
            git(&repo.root, &["branch", "--", branch, &final_head])?;
        }
        None
    };
    let delete_branch = current_branch.as_deref().filter(|branch| {
        args.discard
            && owns_current
            && git(path, &["symbolic-ref", "--short", "--quiet", "HEAD"])
                .as_deref()
                .ok()
                == Some(*branch)
    });
    wt_sys::worktree_remove(&repo.root, path, true)?;
    if let Some(branch) = delete_branch {
        wt_sys::delete_branch(&repo.root, branch, true)?;
    }
    release(&repo, &record)?;
    Ok(json!({ "id": record.id, "archive": archive, "branch": landed }))
}

fn ensure_unlocked(repo: &Repo, path: &Path) -> WtResult<()> {
    if wt_sys::worktree_list_porcelain(&repo.root)?
        .iter()
        .any(|entry| entry.locked && matches_worktree(entry, path))
    {
        return Err(error(
            ErrorCode::InvalidArgs,
            "Worktree is locked. Run git worktree unlock before finishing.",
        ));
    }
    Ok(())
}

fn ensure_clean(path: &Path) -> WtResult<()> {
    let mut dirty_submodules = wt_sys::has_dirty_submodules(path)?;
    let mut ignored = wt_sys::list_ignored_untracked_files(path)?;
    if path.join(".gitmodules").is_file() {
        // Git's status treats submodules as single entries and omits their ignored files.
        let submodules = git(
            path,
            &[
                "submodule",
                "foreach",
                "--quiet",
                "--recursive",
                "printf '%s\\0' \"$displaypath\"",
            ],
        )?;
        for submodule in submodules.split('\0').filter(|name| !name.is_empty()) {
            let dir = wt_core::config::ensure_contained_in_repo(path, Path::new(submodule))?;
            dirty_submodules |= wt_sys::has_dirty_submodules(&dir)?;
            ignored.extend(
                wt_sys::list_ignored_untracked_files(&dir)?
                    .into_iter()
                    .map(|name| format!("{submodule}/{name}")),
            );
        }
    }
    ignored.retain(|name| !disposable(name));
    if dirty_submodules || !ignored.is_empty() {
        let mut reasons = Vec::new();
        if dirty_submodules {
            reasons.push("Worktree has dirty submodules".to_owned());
        }
        if !ignored.is_empty() {
            reasons.push(format!("Ignored untracked paths: {}", ignored.join(", ")));
        }
        return Err(WtError::structured(
            StructuredError::new(
                ErrorCode::DirtyWorktree,
                format!("{}. Use --force to remove anyway.", reasons.join(". ")),
            )
            .with_keys(ignored),
        ));
    }
    let tracked = git(path, &["status", "--porcelain=v1", "-uno"])?;
    let untracked = git(
        path,
        &[
            "ls-files",
            "--others",
            "--exclude-standard",
            "-z",
            "--",
            ":(exclude,glob)**/.DS_Store",
        ],
    )?;
    if !tracked.is_empty() || !untracked.is_empty() {
        return Err(error(
            ErrorCode::DirtyWorktree,
            "Worktree has uncommitted changes",
        ));
    }
    Ok(())
}

fn disposable(name: &str) -> bool {
    name == ".env.wt"
        || name.starts_with(".wt/")
        || name.rsplit('/').next() == Some(".DS_Store")
        || name.starts_with("node_modules/")
        || name.starts_with(".venv/")
        || name.starts_with("target/")
        || name.ends_with("/node_modules/")
}

fn stop_runtime(repo: &Repo, record: &WorkspaceRecord, delete_volumes: bool) -> WtResult<()> {
    for service in repo.store.list_service_ownership(&record.id)? {
        workspace::stop_service(&service, Duration::from_secs(2))?;
        repo.store.delete_service(&record.id, &service.name)?;
    }
    if let Some(project) = &record.compose_project {
        let cwd = if record.path.is_dir() {
            &record.path
        } else {
            &repo.root
        };
        wt_sys::compose_down(cwd, project, delete_volumes)?;
    }
    Ok(())
}

fn release(repo: &Repo, record: &WorkspaceRecord) -> WtResult<()> {
    repo.store.delete_workspace(&record.id)
}

pub(crate) fn reconcile_lazy(repo: &Repo) {
    let _ = (|| -> WtResult<()> {
        let Some(_lock) = wt_store::RepoLock::try_acquire(&repo.common.join("wt/repo.lock"))?
        else {
            return Ok(());
        };
        let entries = wt_sys::worktree_list_porcelain(&repo.root)?;
        let mut workspaces = 0;
        let mut service_budget = 16;
        for record in repo
            .store
            .list_workspaces_for_repo(&repo.id())?
            .into_iter()
            .filter(|record| is_stale(record, &entries))
        {
            let services = repo.store.list_service_ownership(&record.id)?;
            if record.compose_project.is_some()
                && services.is_empty()
                && wt_store::get_ports(&repo.store, &record.id)?.is_empty()
            {
                continue;
            }
            for service in services.iter().take(service_budget) {
                workspace::stop_service(service, Duration::ZERO)?;
                repo.store.delete_service(&record.id, &service.name)?;
            }
            if services.len() <= service_budget && record.compose_project.is_none() {
                release(repo, &record)?;
            } else {
                // Compose shutdown can block on Docker. Retain its metadata for GC.
                wt_store::release_ports(&repo.store, &record.id)?;
            }
            service_budget = service_budget.saturating_sub(services.len());
            workspaces += 1;
            if workspaces == 4 || service_budget == 0 {
                break;
            }
        }
        Ok(())
    })();
}

pub fn gc(apply: bool) -> WtResult<Value> {
    let repo = Repo::discover(&path_or_cwd(None)?)?;
    reconcile(&repo, apply)
}

fn matches_worktree(entry: &wt_sys::GitWorktreeEntry, path: &Path) -> bool {
    entry.path == path || workspace::canonical_worktree_path(&entry.path) == path
}

fn is_stale(record: &WorkspaceRecord, entries: &[wt_sys::GitWorktreeEntry]) -> bool {
    match entries
        .iter()
        .find(|entry| matches_worktree(entry, &record.path))
    {
        Some(entry) => !entry.locked && (entry.prunable || !record.path.is_dir()),
        None => true,
    }
}

fn reconcile(repo: &Repo, apply: bool) -> WtResult<Value> {
    let cache = workspace::local_path(&repo.root, ".worktree.toml")?
        .map(|path| WorktreeConfig::from_file(&path))
        .transpose()?
        .unwrap_or_default()
        .cache;
    let lock = apply.then(|| repo.lock()).transpose()?;
    let entries = wt_sys::worktree_list_porcelain(&repo.root)?;
    let records = repo.store.list_workspaces_for_repo(&repo.id())?;
    let stale = records
        .iter()
        .filter(|record| is_stale(record, &entries))
        .collect::<Vec<_>>();
    let prunable = entries
        .iter()
        .filter(|entry| entry.prunable && !entry.locked)
        .map(|entry| &entry.path)
        .collect::<Vec<_>>();
    let cache_pruned = if apply {
        for record in &stale {
            stop_runtime(repo, record, false)?;
            release(repo, record)?;
        }
        git(&repo.root, &["worktree", "prune", "--expire", "now"])?;
        drop(lock);
        wt_sys::prune_dep_cache(
            None,
            cache.effective_max_bytes(),
            cache.effective_max_age_days(),
        )?
    } else {
        CachePruneReport::default()
    };
    Ok(json!({
        "applied": apply,
        "stale": stale.iter().map(|record| &record.path).collect::<Vec<_>>(),
        "prunable": prunable,
        "cache_pruned": cache_pruned,
    }))
}

pub fn disk() -> WtResult<DiskReport> {
    let repo = Repo::discover(&path_or_cwd(None)?)?;
    let mut roots = wt_sys::worktree_list_porcelain(&repo.root)?
        .into_iter()
        .filter(|entry| entry.path.is_dir())
        .map(|entry| (worktree_label(&entry), entry.path))
        .collect::<Vec<_>>();
    // Git allows one worktree per branch, but detached worktrees can share a directory name.
    let mut uses = BTreeMap::new();
    for (label, _) in &roots {
        *uses.entry(label.clone()).or_insert(0) += 1;
    }
    for (label, path) in &mut roots {
        if uses[label] > 1 {
            *label = path.display().to_string();
        }
    }
    let cache = wt_sys::default_dep_cache_root();
    if cache.is_dir() {
        roots.push(("dependency cache".to_owned(), cache));
    }
    let roots = roots
        .iter()
        .map(|(label, path)| (label.as_str(), path.as_path()))
        .collect::<Vec<_>>();
    wt_sys::analyze_disk_usage(&roots)
}

fn worktree_label(entry: &wt_sys::GitWorktreeEntry) -> String {
    match (&entry.branch, entry.path.file_name()) {
        (Some(branch), _) => branch
            .strip_prefix("refs/heads/")
            .unwrap_or(branch)
            .to_owned(),
        (None, Some(name)) => name.to_string_lossy().into_owned(),
        (None, None) => entry.path.display().to_string(),
    }
}

pub fn disk_json(report: &DiskReport) -> Value {
    let entries = report
        .entries
        .iter()
        .map(|entry| {
            json!({
                "label": entry.label,
                "path": entry.path.to_string_lossy(),
                "apparent_bytes": entry.apparent_bytes,
                "reclaimable_bytes": entry.reclaimable_bytes,
                "shared_bytes": entry.shared_bytes,
                "file_count": entry.file_count,
            })
        })
        .collect::<Vec<_>>();
    json!({
        "exact_physical": report.exact_physical,
        "totals": {
            "apparent_bytes": report.apparent_bytes,
            "physical_bytes": report.physical_bytes,
            "cow_saved_bytes": report.cow_saved_bytes,
        },
        "entries": entries,
    })
}

pub fn disk_human(report: &DiskReport) -> Value {
    let width = report
        .entries
        .iter()
        .map(|entry| entry.label.chars().count())
        .fold("WORKSPACE".len(), usize::max);
    let row = |label: &str, apparent: &str, reclaimable: &str, shared: &str| {
        format!("{label:<width$}  {apparent:>13}  {reclaimable:>11}  {shared:>10}\n")
    };
    let mut output = row("WORKSPACE", "APPARENT (du)", "RECLAIMABLE", "SHARED");
    for entry in &report.entries {
        output += &row(
            &entry.label,
            &human_bytes(entry.apparent_bytes),
            &human_bytes(entry.reclaimable_bytes),
            &human_bytes(entry.shared_bytes),
        );
    }
    for (label, bytes) in [
        ("Total apparent", report.apparent_bytes),
        ("Actual physical on disk", report.physical_bytes),
        ("Saved by APFS CoW", report.cow_saved_bytes),
    ] {
        output += &format!("\n{:<24} {:>10}", format!("{label}:"), human_bytes(bytes));
    }
    if !report.exact_physical {
        output +=
            "\n\nSome files could not be mapped to disk blocks, so these figures are estimates.";
    }
    Value::String(output)
}

fn human_bytes(bytes: u64) -> String {
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut value = bytes as f64 / 1024.0;
    let mut unit = "KiB";
    for next in ["MiB", "GiB", "TiB"] {
        // Compare the rounded value so that nothing prints as "1024.0".
        if value < 1023.95 {
            break;
        }
        value /= 1024.0;
        unit = next;
    }
    format!("{value:.1} {unit}")
}

pub fn doctor(agents: bool, probe: bool) -> WtResult<Value> {
    let repo = Repo::discover(&path_or_cwd(None)?)?;
    let version = wt_sys::git_version()?;
    let candidate = wt_sys::resolve_workspace_root(&repo.root, "doctor")?;
    let parent = candidate.parent().unwrap_or(&repo.root);
    let mut clonefile = None;
    if probe {
        let directory = parent.join(format!(".doctor-{}", std::process::id()));
        fs::create_dir(&directory)?;
        let result = (|| -> WtResult<bool> {
            let source = directory.join("source");
            fs::write(&source, b"wt clonefile probe")?;
            Ok(wt_sys::clone_path(&source, &directory.join("clone"))?
                == wt_sys::CloneOutcome::Cloned)
        })();
        fs::remove_dir_all(directory)?;
        clonefile = Some(result?);
    }
    let hook = hooks_dir(&repo)?.join("post-checkout");
    Ok(json!({
        "git": format!("{}.{}.{}", version.0, version.1, version.2),
        "relative_worktrees": wt_sys::supports_relative_worktrees(version),
        "same_volume": wt_sys::same_volume(&repo.root, parent)?,
        "clonefile": clonefile,
        "noindex": parent.extension().is_some_and(|extension| extension == "noindex"),
        "hook": fs::read_to_string(hook).is_ok_and(|script| script.lines().any(|line| line == HOOK_MARKER)),
        "leases": workspace::port_map(&repo)?,
        "agents": agents.then_some(POINTER),
    }))
}

#[cfg(test)]
mod tests {
    use super::human_bytes;

    #[test]
    fn byte_sizes_change_unit_at_boundaries() {
        for (bytes, expected) in [
            (0, "0 B"),
            (1023, "1023 B"),
            (1024, "1.0 KiB"),
            (1536, "1.5 KiB"),
            ((1 << 20) - 1, "1.0 MiB"),
            (1 << 20, "1.0 MiB"),
            (1 << 30, "1.0 GiB"),
            (1 << 40, "1.0 TiB"),
            (1 << 50, "1024.0 TiB"),
        ] {
            assert_eq!(human_bytes(bytes), expected, "{bytes}");
        }
    }
}
