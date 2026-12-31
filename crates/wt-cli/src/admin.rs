use std::{
    fs::{self, OpenOptions},
    io::{ErrorKind, Write},
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    time::Duration,
};

use serde_json::{Value, json};
use wt_core::{ErrorCode, TrustScope, WorkspaceRecord, WtResult};
use wt_exec::ProvisionLock;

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
            .transpose()?
            .unwrap_or_default();
        if !existing.lines().any(|line| line == POINTER) {
            let mut file = OpenOptions::new()
                .append(true)
                .create(true)
                .open(repo.root.join("AGENTS.md"))?;
            if !existing.is_empty() {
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

fn configured_hooks_dir(repo: &Repo) -> WtResult<Option<PathBuf>> {
    let configured = git_command(&repo.root)
        .args(["config", "--path", "--get", "core.hooksPath"])
        .output()?;
    if configured.status.success() {
        Ok(Some(PathBuf::from(
            String::from_utf8_lossy(&configured.stdout).trim_end_matches('\n'),
        )))
    } else if configured.status.code() == Some(1) {
        Ok(None)
    } else {
        Err(error(
            ErrorCode::GitFailed,
            "Could not resolve core.hooksPath",
        ))
    }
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
    let dir = configured
        .as_ref()
        .map_or_else(|| repo.common.join("hooks"), |dir| repo.root.join(dir));
    let dir = resolve_hook_dir(&dir)?;
    let wrapper = repo.common.join("wt/hooks");
    let marker = wrapper.join(".wt-original-hooks-path");
    if dir == wrapper && marker.is_file() {
        let original = PathBuf::from(fs::read_to_string(marker)?);
        return install_external_hooks(repo, &wrapper, &original);
    }
    if !dir.starts_with(&repo.common) {
        if !resolve_hook_dir(&wrapper)?.starts_with(&repo.common) {
            return Err(error(
                ErrorCode::PathEscape,
                "Wrapper hooks directory escapes Git's common directory",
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
    // Git resolves a relative core.hooksPath from each checkout. Store the shared
    // location so freshly created linked worktrees can find the installed hook.
    if configured.is_some_and(|path| path.is_relative()) {
        set_hooks_dir(repo, &dir)?;
    }
    let path = dir.join("post-checkout");
    let original = dir.join("post-checkout.wt-original");
    let existing = fs::read_to_string(&path).unwrap_or_default();
    if existing.lines().any(|line| line == HOOK_VERSION) {
        return Ok(());
    }
    let managed = existing.lines().any(|line| line == HOOK_MARKER);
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
            if original.symlink_metadata().is_ok() {
                return Err(error(
                    ErrorCode::InvalidArgs,
                    "Existing post-checkout.wt-original prevents installing the hook",
                ));
            }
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

pub fn finish(args: &Finish) -> WtResult<Value> {
    if args.land == args.discard
        || (args.land && (args.force || args.delete_volumes))
        || (args.discard && args.branch.is_some())
    {
        return Err(error(
            ErrorCode::InvalidArgs,
            "Select --land [--branch NAME] or --discard [--force] [--delete-volumes]",
        ));
    }
    let (repo, record) = workspace::locate(args.workspace.as_deref())?;
    reconcile_lazy(&repo);
    if record.path == repo.root {
        return Err(error(
            ErrorCode::InvalidArgs,
            "Cannot remove the main checkout",
        ));
    }
    let _repo_lock = repo.lock()?;
    let _provision = ProvisionLock::wait_timeout(&record.path, Duration::from_secs(120))?;
    let path = &record.path;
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
    let mut archive = None;
    let mut landed = None;
    if args.discard {
        wt_sys::archive_branch_ref(&repo.root, &head, &record.id)?;
        archive = Some(format!("refs/wt/archive/{}", record.id));
    } else {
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
        if Some(branch) != current_branch.as_ref()
            && git(&repo.root, &["rev-parse", "--verify", &target])
                .as_deref()
                .ok()
                != Some(head.as_str())
        {
            git(&repo.root, &["branch", "--", branch, &head])?;
        }
        landed = Some(branch.clone());
    }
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
    if !args.force {
        ensure_clean(path)?;
        if git(path, &["rev-parse", "HEAD"])? != head {
            return Err(error(
                ErrorCode::UnpushedCommits,
                "HEAD changed during teardown",
            ));
        }
    }
    // Git considers ignored runtime artifacts to be data that requires --force.
    // The safety check above has already rejected tracked and nonignored changes.
    wt_sys::worktree_remove(&repo.root, path, true)?;
    if let Some(branch) = current_branch.filter(|_| args.discard && owns_current) {
        wt_sys::delete_branch(&repo.root, &branch, true)?;
    }
    release(&repo, &record)?;
    Ok(json!({ "id": record.id, "archive": archive, "branch": landed }))
}

fn ensure_clean(path: &Path) -> WtResult<()> {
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

fn stop_runtime(repo: &Repo, record: &WorkspaceRecord, delete_volumes: bool) -> WtResult<()> {
    for service in repo.store.services(&record.id)? {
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
        for record in repo.store.list_workspaces()?.into_iter().filter(|record| {
            !record.path.is_dir()
                || !entries
                    .iter()
                    .any(|entry| entry.path == record.path && !entry.prunable)
        }) {
            let services = repo.store.services(&record.id)?;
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

pub(crate) fn reconcile(repo: &Repo, apply: bool) -> WtResult<Value> {
    let _lock = repo.lock()?;
    let entries = wt_sys::worktree_list_porcelain(&repo.root)?;
    let records = repo.store.list_workspaces()?;
    let stale = records
        .iter()
        .filter(|record| {
            !entries
                .iter()
                .any(|entry| entry.path == record.path && !entry.prunable)
                || !record.path.exists()
        })
        .collect::<Vec<_>>();
    let prunable = entries
        .iter()
        .filter(|entry| entry.prunable)
        .map(|entry| &entry.path)
        .collect::<Vec<_>>();
    if apply {
        for record in &stale {
            stop_runtime(repo, record, false)?;
            release(repo, record)?;
        }
        git(&repo.root, &["worktree", "prune", "--expire", "now"])?;
    }
    Ok(
        json!({ "applied": apply, "stale": stale.iter().map(|record| &record.path).collect::<Vec<_>>(), "prunable": prunable }),
    )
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
