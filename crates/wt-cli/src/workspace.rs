use std::{
    collections::{BTreeMap, BTreeSet, hash_map::DefaultHasher},
    fs,
    hash::{Hash, Hasher},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use serde_json::{Value, json};
use wt_core::{
    DependencyStrategy, DepsState, ErrorCode, InspectOutput, OpenOutput, ProvisionStatus,
    TrustScope, WorkspaceRecord, WorkspaceStateFile, WorktreeConfig, WorktreeInclude, WtResult,
    config::{ensure_contained_in_repo, validate_relative_pattern},
};
use wt_exec::{ProvisionLock, RunOptions, ServiceStartOptions};
use wt_store::{RepoLock, Store};

use crate::{
    Inspect, Open, Run, bounded_json, component, error, git, output_limit, path_or_cwd, shell_quote,
};

const CONFIG: &str = ".worktree.toml";
const INCLUDE: &str = ".worktreeinclude";
const PROVISION_INPUTS: &str = ".wt/provision-inputs.json";

pub(crate) struct Repo {
    pub root: PathBuf,
    pub common: PathBuf,
    pub store: Store,
}

impl Repo {
    pub fn discover(path: &Path) -> WtResult<Self> {
        let common = wt_sys::git_common_dir(path)?.canonicalize()?;
        let root = wt_sys::worktree_list_porcelain(path)?
            .into_iter()
            .next()
            .ok_or_else(|| error(ErrorCode::NotARepo, "No Git worktrees"))?
            .path
            .canonicalize()?;
        let store = Store::open(&common.join("wt/state.sqlite3"))?;
        Ok(Self {
            root,
            common,
            store,
        })
    }

    pub fn lock(&self) -> WtResult<RepoLock> {
        RepoLock::acquire(&self.common.join("wt/repo.lock"))
    }

    fn id(&self) -> String {
        self.root.display().to_string()
    }
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

fn nonce() -> String {
    let mut hash = DefaultHasher::new();
    (SystemTime::now(), std::process::id()).hash(&mut hash);
    format!("{:016x}", hash.finish())
}

pub(crate) fn local_path(root: &Path, name: &str) -> WtResult<Option<PathBuf>> {
    validate_relative_pattern(name)?;
    match fs::symlink_metadata(root.join(name)) {
        Ok(_) => Ok(Some(ensure_contained_in_repo(root, Path::new(name))?)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err.into()),
    }
}

pub(crate) fn check_runtime_paths(root: &Path) -> WtResult<()> {
    for name in [
        ".wt",
        ".wt/logs",
        ".wt/state.json",
        ".wt/provision.lock",
        ".wt/provision.log",
        ".wt/recipe",
        PROVISION_INPUTS,
        ".wt/compose.override.yml",
        ".wt/compose.source.json",
        ".env.wt",
    ] {
        match fs::symlink_metadata(root.join(name)) {
            Ok(meta) if meta.is_symlink() => {
                return Err(error(
                    ErrorCode::PathEscape,
                    "Symlink in workspace runtime paths",
                ));
            }
            Ok(_) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(err.into()),
        }
    }
    Ok(())
}

pub(crate) struct Recipe {
    pub config: WorktreeConfig,
    pub setup: Option<PathBuf>,
    pub teardown: Option<PathBuf>,
    checkout: PathBuf,
    hashes: Option<(String, String)>,
    patterns: Vec<String>,
    exec_paths: BTreeSet<PathBuf>,
    trust: Vec<TrustScope>,
}

impl Recipe {
    pub fn load(repo: &Repo, path: &Path) -> WtResult<Self> {
        let root = if local_path(path, CONFIG)?.is_some() || local_path(path, INCLUDE)?.is_some() {
            path
        } else {
            &repo.root
        };
        let config_source = local_path(root, CONFIG)?
            .map(fs::read_to_string)
            .transpose()?;
        let include_source = local_path(root, INCLUDE)?
            .map(fs::read_to_string)
            .transpose()?;
        let config = config_source
            .as_deref()
            .map(WorktreeConfig::from_toml_str)
            .transpose()?
            .unwrap_or_default();
        let include = include_source
            .as_deref()
            .map(WorktreeInclude::parse)
            .transpose()?;
        let mut trust = Vec::new();
        if config.requires_secret_trust(include.as_ref()) {
            trust.push(TrustScope::Secrets);
        }
        let automatic_install = wt_sys::deps::dependency_targets(path, Some(&config))?
            .iter()
            .any(|(manager, _)| {
                manager.name().is_some_and(|name| {
                    config
                        .deps
                        .get(name)
                        .is_none_or(|adapter| adapter.strategy != DependencyStrategy::Skip)
                })
            });
        if config.requires_exec_trust()
            || config.compose.is_some()
            || automatic_install
            || (config_source.is_some() && trust.is_empty())
        {
            trust.push(TrustScope::Exec);
        }
        let mut exec_inputs = BTreeSet::from(crate::trust_inputs::DEPENDENCY_INPUTS);
        for adapter in config.deps.values() {
            if let Some(lock) = &adapter.lock
                && adapter.dir.is_none()
            {
                exec_inputs.insert(lock);
            }
        }
        if let Some(file) = config
            .compose
            .as_ref()
            .and_then(|compose| compose.file.as_deref())
        {
            exec_inputs.insert(file);
        }
        let resolve = |name: &str| ensure_contained_in_repo(path, Path::new(name));
        let setup = config.hooks.setup.as_deref().map(resolve).transpose()?;
        let teardown = config.hooks.teardown.as_deref().map(resolve).transpose()?;
        let mut inputs = [(CONFIG, config_source), (INCLUDE, include_source)]
            .into_iter()
            .map(|(name, source)| (PathBuf::from(name), source.map(String::into_bytes)))
            .collect::<Vec<_>>();
        let mut exec_paths = exec_inputs
            .iter()
            .map(PathBuf::from)
            .collect::<BTreeSet<_>>();
        exec_paths.extend([CONFIG, INCLUDE, "AGENTS.md", "CLAUDE.md"].map(PathBuf::from));
        let hashes = if inputs.iter().any(|(_, contents)| contents.is_some()) {
            let secrets = wt_store::trust::hash_trust_inputs(&inputs);
            for (name, script) in config
                .hooks
                .setup
                .iter()
                .zip(&setup)
                .chain(config.hooks.teardown.iter().zip(&teardown))
            {
                inputs.push((PathBuf::from(name), Some(fs::read(script)?)));
            }
            for name in exec_inputs {
                inputs.push((
                    PathBuf::from(name),
                    local_path(path, name)?.map(fs::read).transpose()?,
                ));
            }
            exec_paths.extend(crate::trust_inputs::extend(path, &mut inputs)?);
            for adapter in config.deps.values().filter(|adapter| adapter.dir.is_some()) {
                exec_paths.extend(crate::trust_inputs::extend_dependency_dir(
                    path,
                    adapter,
                    &mut inputs,
                )?);
            }
            Some((secrets, wt_store::trust::hash_trust_inputs(&inputs)))
        } else {
            None
        };
        let mut patterns = config.files.clone.clone();
        patterns.extend(include.into_iter().flat_map(|value| value.patterns));
        for pattern in &patterns {
            validate_relative_pattern(pattern)?;
            if !pattern.contains(['*', '?', '[', '{', '!']) {
                local_path(&repo.root, pattern)?;
            }
        }
        Ok(Self {
            config,
            setup,
            teardown,
            checkout: path.to_path_buf(),
            hashes,
            patterns,
            exec_paths,
            trust,
        })
    }

    pub fn validate_clone_sources(&self, repo: &Repo) -> WtResult<()> {
        for name in self.clone_matches(&repo.root)? {
            match ensure_contained_in_repo(&repo.root, &name) {
                Err(wt_core::WtError::Io(err))
                    if err.kind() == std::io::ErrorKind::NotFound
                        && fs::symlink_metadata(repo.root.join(name)).is_err() => {}
                result => {
                    result?;
                }
            }
        }
        Ok(())
    }

    fn clone_matches(&self, root: &Path) -> WtResult<Vec<PathBuf>> {
        use std::os::unix::ffi::OsStrExt;

        if self.patterns.is_empty() {
            return Ok(Vec::new());
        }
        let files =
            crate::git_command(root)
                .args(["ls-files", "--cached", "--others", "-z", "--"])
                .args(self.patterns.iter().flat_map(|pattern| {
                    [format!(":(glob){pattern}"), format!(":(glob){pattern}/**")]
                }))
                .output()?;
        if !files.status.success() {
            return Err(error(
                ErrorCode::InvalidArgs,
                "Invalid worktree include pattern",
            ));
        }
        Ok(files
            .stdout
            .split(|byte| *byte == 0)
            .filter(|name| !name.is_empty())
            .map(|name| PathBuf::from(std::ffi::OsStr::from_bytes(name)))
            .collect())
    }

    fn redactions(&self, root: &Path) -> WtResult<Vec<String>> {
        let mut paths = self
            .clone_matches(root)?
            .into_iter()
            .collect::<BTreeSet<_>>();
        paths.insert(PathBuf::from(".env.wt"));
        for entry in fs::read_dir(root)? {
            let name = entry?.file_name();
            if name.as_encoded_bytes().starts_with(b".env") {
                paths.insert(PathBuf::from(name));
            }
        }
        let mut secrets = BTreeSet::new();
        for name in paths {
            let file = match ensure_contained_in_repo(root, &name) {
                Ok(path) if path.is_file() => path,
                Ok(_) => continue,
                Err(wt_core::WtError::Io(err)) if err.kind() == std::io::ErrorKind::NotFound => {
                    continue;
                }
                Err(err) => return Err(err),
            };
            if name.as_os_str().as_encoded_bytes().starts_with(b".env") {
                secrets.extend(wt_exec::load_env_file(&file)?.into_values());
            } else if let Ok(contents) = fs::read_to_string(file) {
                for line in contents
                    .lines()
                    .map(str::trim)
                    .filter(|line| !line.is_empty())
                {
                    secrets.insert(line.to_owned());
                    if let Some((_, value)) = line.split_once('=') {
                        secrets.insert(value.trim().trim_matches(['\'', '"']).to_owned());
                    }
                }
            }
        }
        Ok(secrets.into_iter().collect())
    }

    pub fn hash(&self, scope: TrustScope) -> Option<&str> {
        self.hashes.as_ref().map(|(secrets, exec)| match scope {
            TrustScope::Secrets => secrets.as_str(),
            TrustScope::Exec => exec.as_str(),
        })
    }

    fn digest(&self, path: &Path) -> WtResult<String> {
        let provision = if self.trust.contains(&TrustScope::Exec) {
            wt_sys::compute_workspace_provision_digest(path, Some(&self.config))?
        } else {
            wt_sys::detect_repo_recipe(path, Some(&self.config))?.cache_key
        };
        let trust = self.hash(TrustScope::Exec).unwrap_or_default();
        Ok(format!("{provision}:{trust}"))
    }

    pub fn check_scope(&self, repo: &Repo, scope: TrustScope) -> WtResult<()> {
        let hash = self.hash(scope).ok_or_else(|| {
            error(
                ErrorCode::UntrustedConfig,
                "Run wt init and wt trust --exec to enable dependency provisioning",
            )
        })?;
        if self.checkout != repo.root {
            match wt_store::check_trust(&repo.store, &self.checkout, hash, &[scope]) {
                Ok(()) => return Ok(()),
                Err(err) if err.to_structured().code == ErrorCode::UntrustedConfig => {}
                Err(err) => return Err(err),
            }
        }
        wt_store::check_trust(&repo.store, &repo.root, hash, &[scope])
    }

    fn recheck_exec(&self, repo: &Repo, path: &Path) -> WtResult<()> {
        let current = Self::load(repo, path)?;
        if current.hash(TrustScope::Exec) != self.hash(TrustScope::Exec) {
            return Err(error(
                ErrorCode::UntrustedConfig,
                "Executable inputs changed during provisioning",
            ));
        }
        current.check_scope(repo, TrustScope::Exec)
    }

    pub fn check(&self, repo: &Repo) -> WtResult<()> {
        for &scope in &self.trust {
            self.check_scope(repo, scope)?;
        }
        Ok(())
    }
}

fn record(repo: &Repo, path: PathBuf, id: String, base_ref: String) -> WorkspaceRecord {
    WorkspaceRecord {
        id,
        repo_id: repo.id(),
        repo_root: repo.root.clone(),
        path,
        branch: None,
        base_ref,
        request_id: None,
        status: ProvisionStatus::Provisioning,
        deps: DepsState::Provisioning,
        created_at: now(),
        updated_at: now(),
        pgid: None,
        compose_project: None,
    }
}

fn workspace_path(path: Option<&Path>) -> WtResult<PathBuf> {
    match path_or_cwd(path) {
        Err(wt_core::WtError::Io(err)) if err.kind() == std::io::ErrorKind::NotFound => {
            let Some(id) = path.and_then(Path::to_str).filter(|id| component(id)) else {
                return Err(err.into());
            };
            let repo = Repo::discover(&path_or_cwd(None)?)?;
            repo.store
                .get_workspace(id)?
                .map(|record| record.path)
                .ok_or_else(|| error(ErrorCode::WorkspaceNotFound, "Unknown workspace ID"))
        }
        result => result,
    }
}

pub(crate) fn locate(path: Option<&Path>) -> WtResult<(Repo, WorkspaceRecord)> {
    let path = workspace_path(path)?;
    let root = wt_sys::repo_root(&path)?.canonicalize()?;
    let repo = Repo::discover(&root)?;
    let record = repo.store.find_by_path(&root)?.ok_or_else(|| {
        error(
            ErrorCode::WorkspaceNotFound,
            "Worktree has not been adopted",
        )
    })?;
    check_runtime_paths(&root)?;
    Ok((repo, record))
}

fn make_state(repo: &Repo, record: &WorkspaceRecord) -> WtResult<WorkspaceStateFile> {
    let ports = wt_store::get_ports(&repo.store, &record.id)?;
    Ok(WorkspaceStateFile {
        id: record.id.clone(),
        path: record.path.clone(),
        branch: record.branch.clone(),
        status: record.status,
        deps: record.deps,
        urls: ports
            .iter()
            .map(|(name, port)| (name.clone(), format!("http://localhost:{port}")))
            .collect(),
        ports,
        services: Vec::new(),
        verify: None,
        instructions: Vec::new(),
        last_error: None,
        updated_at: record.updated_at,
    })
}

fn persist(
    repo: &Repo,
    record: &mut WorkspaceRecord,
    state: &mut WorkspaceStateFile,
) -> WtResult<()> {
    record.status = state.status;
    record.deps = state.deps;
    record.updated_at = now();
    state.updated_at = record.updated_at;
    repo.store.upsert_workspace(record)?;
    state.services.clear();
    wt_store::write_state_file(&record.path, state)
}

fn output(mut state: WorkspaceStateFile) -> WtResult<OpenOutput> {
    let mut output = OpenOutput {
        id: state.id,
        cwd: state.path,
        branch: state.branch,
        ready: state.status == ProvisionStatus::Ready,
        status: state.status,
        deps: state.deps,
        urls: state.urls,
        verify: state.verify,
        instructions: state.instructions,
        error: state.last_error.take(),
    };
    while wt_core::estimate_tokens(&serde_json::to_string(&output)?) > wt_core::MAX_OPEN_TOKENS {
        if output.instructions.pop().is_some()
            || output.urls.pop_last().is_some()
            || output.verify.take().is_some()
        {
            continue;
        }
        break;
    }
    Ok(output)
}

pub fn open_json(output: OpenOutput) -> WtResult<Value> {
    let fallback = json!({"ready": output.ready, "status": output.status,
                          "deps": output.deps, "error": output_limit()});
    Ok(bounded_json(
        serde_json::to_value(output)?,
        wt_core::MAX_OPEN_TOKENS,
        fallback,
    ))
}

pub fn open(args: &Open) -> WtResult<OpenOutput> {
    let cwd = path_or_cwd(None)?;
    let repo = Repo::discover(&cwd)?;
    let slug = args.slug.as_deref().unwrap_or("work");
    if !component(slug) || slug.len() > 40 {
        return Err(error(
            ErrorCode::InvalidArgs,
            "Slug must be 1–40 ASCII letters, digits, hyphens or underscores",
        ));
    }
    let lock = repo.lock()?;
    let replay = args
        .request_id
        .as_ref()
        .map(|id| repo.store.find_by_request_id(&repo.id(), id))
        .transpose()?
        .flatten();
    let is_replay = replay.is_some();
    let record = if let Some(record) = replay {
        record
    } else {
        if args
            .base
            .as_deref()
            .is_some_and(|base| base.starts_with('-'))
        {
            return Err(error(ErrorCode::InvalidArgs, "Invalid base ref"));
        }
        Recipe::load(&repo, &wt_sys::repo_root(&cwd)?)?.check(&repo)?;
        let base = args.base.as_deref().unwrap_or("HEAD");
        let base = git(
            &cwd,
            &[
                "rev-parse",
                "--verify",
                "--end-of-options",
                &format!("{base}^{{commit}}"),
            ],
        )?;
        let id = nonce();
        let path = wt_sys::resolve_workspace_root(&repo.root, &id)?;
        let mut record = record(&repo, path, id, base);
        record.branch = (!args.detached).then(|| wt_sys::format_branch_name(slug, &record.id[..4]));
        record.request_id.clone_from(&args.request_id);
        repo.store.upsert_workspace(&record)?;
        record
    };
    let source_recipe = Recipe::load(&repo, &wt_sys::repo_root(&cwd)?)?;
    let sparse_dirs: Vec<String> = if !args.sparse.is_empty() {
        args.sparse.clone()
    } else {
        source_recipe.config.git.sparse.clone()
    };
    wt_sys::validate_sparse_dirs(&sparse_dirs)?;
    if !wt_sys::worktree_list_porcelain(&repo.root)?
        .iter()
        .any(|entry| entry.path == record.path && !entry.prunable)
    {
        wt_sys::ensure_info_exclude(&repo.common, &[".env.wt", ".wt/"])?;
        wt_sys::worktree_add_sparse(
            &repo.root,
            &record.path,
            &record.base_ref,
            record.branch.as_deref(),
            record.branch.is_none(),
            &sparse_dirs,
        )?;
    }
    if !is_replay && let Some(branch) = &record.branch {
        repo.store.mark_owned_branch(&record.id, branch)?;
    }
    drop(lock);
    adopt(Some(&record.path), Some(Duration::from_secs(120)), false)
}

pub fn adopt(path: Option<&Path>, wait: Option<Duration>, from_hook: bool) -> WtResult<OpenOutput> {
    let root = wt_sys::repo_root(&path_or_cwd(path)?)?.canonicalize()?;
    let repo = Repo::discover(&root)?;
    if !from_hook {
        crate::admin::reconcile_lazy(&repo);
    }
    let lock = if from_hook {
        RepoLock::try_acquire(&repo.common.join("wt/repo.lock"))?
            .ok_or_else(|| error(ErrorCode::ProvisionTimeout, "Repository lock is busy"))?
    } else {
        repo.lock()?
    };
    check_runtime_paths(&root)?;
    wt_sys::ensure_info_exclude(&repo.common, &[".env.wt", ".wt/"])?;
    let mut record = match repo.store.find_by_path(&root)? {
        Some(record) => record,
        None => record(
            &repo,
            root.clone(),
            nonce(),
            git(&root, &["rev-parse", "HEAD"])?,
        ),
    };
    record.branch = git(&root, &["symbolic-ref", "--quiet", "--short", "HEAD"]).ok();
    let recipe = Recipe::load(&repo, &root)?;
    if let Err(err) = recipe.check(&repo) {
        let mut state = make_state(&repo, &record)?;
        state.status = ProvisionStatus::BlockedTrust;
        state.last_error = Some(err.to_structured());
        persist(&repo, &mut record, &mut state)?;
        return if from_hook { output(state) } else { Err(err) };
    }
    let previous = wt_store::read_state_file(&root)?;
    let digest_matches = !from_hook
        && record.status == ProvisionStatus::Ready
        && !provision_inputs_changed(&root)
        && repo.store.provision_digest(&record.id)?.as_deref() == Some(&recipe.digest(&root)?);
    if let Some(state) = previous.as_ref().filter(|state| {
        state.id == record.id && state.status == ProvisionStatus::Ready && digest_matches
    }) {
        let mut state = state.clone();
        if state.branch != record.branch {
            state.branch.clone_from(&record.branch);
            persist(&repo, &mut record, &mut state)?;
        }
        return output(state);
    }
    if let Some(_provision) = ProvisionLock::try_acquire(&root)? {
        repo.store.upsert_workspace(&record)?;
        let mut requested = recipe.config.ports.clone();
        for (name, service) in &recipe.config.services {
            if service.preferred_port.is_some() || service.port_env.is_some() {
                requested
                    .entry(name.clone())
                    .or_insert(service.preferred_port.unwrap_or(0));
            }
        }
        let mut state = make_state(&repo, &record)?;
        if let Err(err) = wt_store::allocate_ports(&repo.store, &record.id, &requested) {
            state.status = ProvisionStatus::BlockedPort;
            state.last_error = Some(err.to_structured());
            persist(&repo, &mut record, &mut state)?;
            return Err(err);
        }
        if recipe.config.compose.is_some() {
            record.compose_project = Some(wt_sys::compose_project_name(
                &repo.root.file_name().unwrap_or_default().to_string_lossy(),
                &record.id,
            ));
        }
        state = make_state(&repo, &record)?;
        let cache_env = wt_sys::prepare_build_cache_env(&repo.id(), &recipe.config.cache, None)?;
        wt_store::write_env_files_with_extra(
            &root,
            &state.ports,
            record.compose_project.as_deref(),
            &cache_env,
        )?;
        if root != repo.root {
            wt_sys::configure_worktree_git(
                &root,
                recipe.config.git.fsmonitor,
                &recipe.config.git.sparse,
            )?;
            clone_fast_env(&repo.root, &root, &recipe.patterns)?;
        }
        state.status = ProvisionStatus::Provisioning;
        state.deps = DepsState::Provisioning;
        persist(&repo, &mut record, &mut state)?;
        wt_exec::spawn_detached_worker(
            &std::env::current_exe()?,
            &["_provision".into(), root.to_string_lossy().into_owned()],
            &root.join(".wt/provision.log"),
        )?;
    }
    drop(lock);
    let state = match wait {
        Some(timeout) => wait_for_state(&root, timeout)?,
        None => wt_store::read_state_file(&root)?,
    }
    .unwrap_or(make_state(&repo, &record)?);
    output(state)
}

fn fast_env_pattern(pattern: &str) -> bool {
    pattern == ".env*"
        || (pattern.starts_with(".env") && !pattern.contains(['*', '?', '[', '{', '/']))
}

fn clone_fast_env(source: &Path, destination: &Path, patterns: &[String]) -> WtResult<()> {
    if !patterns.iter().any(|pattern| fast_env_pattern(pattern)) {
        return Ok(());
    }
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if name == ".env.wt"
            || !name.starts_with(".env")
            || !patterns
                .iter()
                .any(|pattern| pattern == name || pattern == ".env*")
            || destination.join(name).symlink_metadata().is_ok()
        {
            continue;
        }
        let source = ensure_contained_in_repo(source, Path::new(name))?;
        if source.is_file() {
            let staged = destination.join(".wt").join(format!("env-{}", nonce()));
            wt_sys::clone_path(&source, &staged)?;
            let result = fs::hard_link(&staged, destination.join(name));
            let _ = fs::remove_file(&staged);
            result.or_else(|err| match err.kind() {
                std::io::ErrorKind::AlreadyExists => Ok(()),
                _ => Err(err),
            })?;
        }
    }
    Ok(())
}

fn clone_slow_files(source: &Path, destination: &Path, patterns: &[String]) -> WtResult<()> {
    if patterns.is_empty() {
        return Ok(());
    }

    fn merge(source: &Path, destination: &Path) -> WtResult<()> {
        match fs::symlink_metadata(destination) {
            Ok(meta) if meta.is_symlink() => {
                Err(error(ErrorCode::PathEscape, "Symlink in clone destination"))
            }
            Ok(meta) if meta.is_dir() && source.symlink_metadata()?.is_dir() => {
                for entry in fs::read_dir(source)? {
                    let entry = entry?;
                    merge(&entry.path(), &destination.join(entry.file_name()))?;
                }
                Ok(())
            }
            Ok(_) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                Ok(fs::rename(source, destination)?)
            }
            Err(err) => Err(err.into()),
        }
    }

    let staging = destination.join(".wt").join(format!("clone-{}", nonce()));
    fs::create_dir(&staging)?;
    let result = (|| -> WtResult<()> {
        wt_sys::clone_trusted_files(source, &staging, patterns)?;
        for entry in fs::read_dir(&staging)? {
            let entry = entry?;
            let name = entry.file_name();
            if name != ".wt" && name != ".env.wt" {
                merge(&entry.path(), &destination.join(name))?;
            }
        }
        Ok(())
    })();
    let cleanup = fs::remove_dir_all(staging);
    result?;
    Ok(cleanup?)
}

pub fn hook_adopt_worker(path: &Path) -> WtResult<()> {
    let path = std::env::current_dir()?.join(path);
    let linked = path
        .ancestors()
        .find(|dir| dir.join(".git").exists())
        .is_some_and(|dir| {
            fs::read_to_string(dir.join(".git"))
                .ok()
                .and_then(|gitfile| {
                    gitfile
                        .trim_end()
                        .strip_prefix("gitdir: ")
                        .map(str::to_owned)
                })
                .is_some_and(|gitdir| dir.join(gitdir).join("commondir").is_file())
        });
    if linked {
        adopt(Some(&path), None, true)?;
    }
    Ok(())
}

pub fn hook_adopt(path: Option<&Path>) -> WtResult<()> {
    let worker_deadline = Instant::now() + Duration::from_millis(185);
    let total_deadline = Instant::now() + Duration::from_millis(235);
    let path = path.unwrap_or_else(|| Path::new("."));
    let exe = std::env::current_exe()?;
    let mut child = Command::new(&exe)
        .arg("_hook-adopt")
        .arg(path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    loop {
        if let Some(status) = child.try_wait()? {
            if status.success() {
                return Ok(());
            }
            break;
        }
        if Instant::now() >= worker_deadline {
            let _ = child.kill();
            let _ = child.wait();
            break;
        }
        thread::sleep(Duration::from_millis(3));
    }
    if Instant::now() >= total_deadline {
        return Ok(());
    }
    Command::new(exe)
        .arg("adopt")
        .arg(path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    Ok(())
}

fn wait_for_state(path: &Path, timeout: Duration) -> WtResult<Option<WorkspaceStateFile>> {
    let start = Instant::now();
    loop {
        let state = wt_store::read_state_file(path)?;
        if !state
            .as_ref()
            .is_some_and(|state| state.status == ProvisionStatus::Provisioning)
        {
            return Ok(state);
        }
        let remaining = timeout.saturating_sub(start.elapsed());
        if remaining.is_zero() {
            return Ok(state);
        }
        match ProvisionLock::wait_timeout(path, remaining) {
            Ok(lock) => drop(lock),
            Err(err) if err.to_structured().code == ErrorCode::ProvisionTimeout => {
                return wt_store::read_state_file(path);
            }
            Err(err) => return Err(err),
        }
        thread::sleep(remaining.min(Duration::from_millis(10)));
    }
}

pub fn provision(path: &Path) -> WtResult<()> {
    let (repo, record) = locate(Some(path))?;
    crate::admin::reconcile_lazy(&repo);
    let _lock = ProvisionLock::wait_timeout(&record.path, Duration::from_secs(120))?;
    let Some(mut record) = repo.store.get_workspace(&record.id)? else {
        return Ok(());
    };
    let mut state = wt_store::read_state_file(&record.path)?.unwrap_or(make_state(&repo, &record)?);
    if record.status != ProvisionStatus::Provisioning {
        return Ok(());
    }
    state.services.clear();
    state.last_error = None;
    let result = provision_recipe(&repo, &record, &mut state);
    match result {
        Ok((deps, digest)) => {
            repo.store.set_provision_digest(&record.id, &digest)?;
            state.status = ProvisionStatus::Ready;
            state.deps = deps;
        }
        Err(err) => {
            let diagnostic = err.to_structured();
            state.status = if diagnostic.code == ErrorCode::UntrustedConfig {
                ProvisionStatus::BlockedTrust
            } else {
                ProvisionStatus::DegradedDeps
            };
            state.deps = DepsState::Failed;
            state.last_error = Some(diagnostic);
        }
    }
    persist(&repo, &mut record, &mut state)
}

fn provision_recipe(
    repo: &Repo,
    record: &WorkspaceRecord,
    state: &mut WorkspaceStateFile,
) -> WtResult<(DepsState, String)> {
    let path = &record.path;
    let recipe = Recipe::load(repo, path)?;
    recipe.check(repo)?;
    if *path != repo.root {
        let slow = recipe
            .patterns
            .iter()
            .filter(|pattern| !fast_env_pattern(pattern))
            .cloned()
            .collect::<Vec<_>>();
        clone_slow_files(&repo.root, path, &slow)?;
    }
    check_runtime_paths(path)?;
    let recipe = Recipe::load(repo, path)?;
    recipe.check(repo)?;
    let digest = recipe.digest(path)?;
    let fingerprints = ProvisionSnapshot {
        files: provision_inputs(path, recipe.exec_paths.iter())?,
        dependency_dirs: recipe
            .config
            .deps
            .values()
            .filter_map(|adapter| adapter.dir.clone())
            .collect(),
    };
    let summary = wt_sys::detect_repo_recipe(path, Some(&recipe.config))?;
    wt_store::put_recipe(&repo.store, &summary)?;
    state.verify = summary.verify_cmd;
    state.instructions = summary.instructions;
    if let Some(file) = recipe
        .config
        .compose
        .as_ref()
        .and_then(|compose| compose.file.as_deref())
    {
        recipe.check_scope(repo, TrustScope::Exec)?;
        write_compose_override(path, &repo.common, Path::new(file))?;
    }
    let mut deps = DepsState::Skipped;
    for (manager, dir) in wt_sys::deps::dependency_targets(path, Some(&recipe.config))? {
        let adapter = manager.name().and_then(|name| recipe.config.deps.get(name));
        if adapter.is_some_and(|adapter| adapter.strategy == DependencyStrategy::Skip) {
            continue;
        }
        recipe.recheck_exec(repo, path)?;
        if let Some(cmd) = adapter.and_then(|adapter| adapter.run.as_deref()) {
            let command = if dir == *path {
                cmd.to_owned()
            } else {
                format!(
                    "cd {} && {{\n{cmd}\n}}",
                    shell_quote(&dir.to_string_lossy())
                )
            };
            run_setup(&recipe, path, &command, "dependency-setup")?;
            deps = DepsState::Installed;
        } else {
            let outcome = wt_sys::provision_deps_with_outcome(
                &dir,
                manager,
                &wt_sys::default_dep_cache_root(),
            )?;
            if outcome.cross_volume_fallback {
                state.last_error = Some(wt_core::StructuredError::new(
                    ErrorCode::CrossVolume,
                    "Copied dependencies after clone fallback",
                ));
            }
            if deps != DepsState::Installed {
                deps = outcome.state;
            }
        }
    }
    let recipe = Recipe::load(repo, path)?;
    if let Some(script) = &recipe.setup {
        recipe.check_scope(repo, TrustScope::Exec)?;
        run_setup(
            &recipe,
            path,
            &shell_quote(&script.to_string_lossy()),
            "setup",
        )?;
    }
    wt_store::atomic_write(
        &path.join(PROVISION_INPUTS),
        &serde_json::to_vec(&fingerprints)?,
    )?;
    Ok((deps, digest))
}

fn write_compose_override(path: &Path, common: &Path, file: &Path) -> WtResult<()> {
    let file = ensure_contained_in_repo(path, file)?;
    let output = Command::new("docker")
        .args(["compose", "-f"])
        .arg(&file)
        .args(["config", "--services"])
        .current_dir(path)
        .stdin(Stdio::null())
        .output()?;
    if !output.status.success() {
        return Err(error(
            ErrorCode::Internal,
            format!("Docker Compose config exited with {}", output.status),
        ));
    }
    let bind_path = common
        .to_str()
        .ok_or_else(|| {
            error(
                ErrorCode::InvalidArgs,
                "Git directory must be valid UTF-8 for Compose",
            )
        })?
        .replace('$', "$$");
    let services = String::from_utf8(output.stdout).map_err(std::io::Error::other)?;
    let services = services
        .lines()
        .filter(|name| !name.is_empty())
        .map(|name| {
            (
                name,
                json!({
                    "volumes": [{"type": "bind", "source": bind_path, "target": bind_path,
                                 "read_only": true, "bind": {"create_host_path": false}}]
                }),
            )
        })
        .collect::<BTreeMap<_, _>>();
    wt_store::atomic_write(
        &path.join(".wt/compose.source.json"),
        &serde_json::to_vec(&file)?,
    )?;
    wt_store::atomic_write(
        &path.join(".wt/compose.override.yml"),
        &serde_json::to_vec_pretty(&json!({"services": services}))?,
    )?;
    Ok(())
}

pub(crate) fn run_setup(recipe: &Recipe, path: &Path, cmd: &str, label: &str) -> WtResult<()> {
    let redactions = recipe.redactions(path)?;
    let output = wt_exec::run_in_workspace_with_redactions(
        RunOptions {
            cwd: path.to_path_buf(),
            cmd: cmd.into(),
            run_id: format!("{label}-{}", nonce()),
        },
        &redactions,
    )?;
    if !output.ok {
        return Err(error(
            ErrorCode::Internal,
            format!("{label} exited with status {}", output.exit),
        ));
    }
    Ok(())
}

const STALE_PROVISION: &str = "Provisioning inputs changed";

type ProvisionInputs = BTreeMap<PathBuf, Option<(u64, SystemTime)>>;

fn provision_inputs<'a>(
    root: &Path,
    paths: impl IntoIterator<Item = &'a PathBuf>,
) -> WtResult<ProvisionInputs> {
    paths
        .into_iter()
        .map(|name| {
            let stat = match ensure_contained_in_repo(root, name)
                .and_then(|path| Ok(fs::metadata(path)?))
            {
                Ok(metadata) => Some((metadata.len(), metadata.modified()?)),
                Err(wt_core::WtError::Io(err)) if err.kind() == std::io::ErrorKind::NotFound => {
                    None
                }
                Err(err) => return Err(err),
            };
            Ok((name.clone(), stat))
        })
        .collect()
}

#[derive(serde::Serialize, serde::Deserialize)]
struct ProvisionSnapshot {
    files: ProvisionInputs,
    dependency_dirs: BTreeSet<String>,
}

fn provision_inputs_changed(root: &Path) -> bool {
    let snapshot = fs::read(root.join(PROVISION_INPUTS))
        .ok()
        .and_then(|bytes| {
            serde_json::from_slice::<ProvisionSnapshot>(&bytes)
                .ok()
                .or_else(|| {
                    serde_json::from_slice::<ProvisionInputs>(&bytes)
                        .ok()
                        .map(|files| ProvisionSnapshot {
                            files,
                            dependency_dirs: BTreeSet::new(),
                        })
                })
        });
    snapshot.is_none_or(|snapshot| {
        let Ok(current_members) = crate::trust_inputs::workspace_member_manifests(root) else {
            return true;
        };
        let mut keys: BTreeSet<PathBuf> = snapshot.files.keys().cloned().collect();
        keys.extend(current_members);
        for dir in &snapshot.dependency_dirs {
            let Ok(members) = wt_sys::deps::resolve_dependency_dir(root, dir)
                .and_then(|dir| crate::trust_inputs::workspace_member_manifests(&dir))
            else {
                return true;
            };
            keys.extend(
                members
                    .into_iter()
                    .map(|member| Path::new(dir).join(member)),
            );
        }
        provision_inputs(root, keys.iter()).ok().as_ref() != Some(&snapshot.files)
    })
}

fn mark_stale(state: &mut WorkspaceStateFile) {
    state.status = ProvisionStatus::DegradedDeps;
    state.deps = DepsState::Failed;
    state.last_error = Some(
        wt_core::StructuredError::new(ErrorCode::InvalidArgs, STALE_PROVISION)
            .with_fix("Run wt adopt --wait to reprovision the workspace"),
    );
}

pub fn run(args: &Run) -> WtResult<Value> {
    let (repo, mut record) = locate(args.workspace.as_deref())?;
    crate::admin::reconcile_lazy(&repo);
    let timeout = Duration::from_secs(args.wait_timeout);
    let start = Instant::now();
    if wait_for_state(&record.path, timeout)?
        .is_some_and(|state| state.status == ProvisionStatus::Provisioning)
    {
        return Err(error(
            ErrorCode::ProvisionTimeout,
            "Workspace is still provisioning",
        ));
    }
    let _lock = ProvisionLock::wait_timeout(&record.path, timeout.saturating_sub(start.elapsed()))?;
    let recipe = Recipe::load(&repo, &record.path)?;
    let trust = recipe.check(&repo);
    let mut state = wt_store::read_state_file(&record.path)?;
    if let Some(state) = state
        .as_mut()
        .filter(|state| state.status == ProvisionStatus::Ready)
    {
        let stored = repo.store.provision_digest(&record.id)?;
        let stored_exec_hash = stored
            .as_deref()
            .and_then(|digest| digest.rsplit_once(':'))
            .map(|(_, hash)| hash);
        let stale = provision_inputs_changed(&record.path)
            || stored_exec_hash != Some(recipe.hash(TrustScope::Exec).unwrap_or_default())
            || (trust.is_ok() && stored.as_deref() != Some(&recipe.digest(&record.path)?));
        if stale {
            mark_stale(state);
            persist(&repo, &mut record, state)?;
        }
    }
    if let Some(diagnostic) = state
        .and_then(|state| state.last_error)
        .filter(|diagnostic| diagnostic.msg == STALE_PROVISION)
    {
        return Err(wt_core::WtError::structured(diagnostic));
    }
    trust?;
    if let Some(name) = &args.service {
        let config = recipe
            .config
            .services
            .get(name)
            .ok_or_else(|| error(ErrorCode::InvalidArgs, "Unknown service"))?;
        let state = make_state(&repo, &record)?;
        if let Some(mut service) = repo
            .store
            .services(&record.id)?
            .into_iter()
            .find(|service| service.name == *name)
        {
            service.healthy = service_is_alive(&service);
            if service.healthy {
                return Ok(bounded_json(
                    serde_json::to_value(service)?,
                    wt_core::MAX_RUN_PASS_TOKENS,
                    json!({"error": output_limit()}),
                ));
            }
            stop_service(&service, Duration::ZERO)?;
            repo.store.delete_service(&record.id, name)?;
        }
        let port_export = match (&config.port_env, state.ports.get(name)) {
            (Some(key), Some(port)) if valid_env_name(key) => format!("export {key}={port}; "),
            (Some(_), _) => {
                return Err(error(
                    ErrorCode::InvalidArgs,
                    "Service port_env requires a valid environment name and a port lease",
                ));
            }
            (None, _) => String::new(),
        };
        recipe.check_scope(&repo, TrustScope::Exec)?;
        let service = wt_exec::start_service(ServiceStartOptions {
            cwd: record.path.clone(),
            name: name.clone(),
            cmd: format!("{port_export}{}", config.cmd),
            health: config
                .health
                .as_ref()
                .map(|health| format!("{port_export}{health}")),
            ready_timeout: Duration::from_secs(config.ready_timeout_secs.unwrap_or(30)),
            url: state.urls.get(name).cloned(),
        })?;
        if let Err(err) = repo.store.put_service(&record.id, &service) {
            let _ = stop_service(&service, Duration::from_secs(1));
            return Err(err);
        }
        return Ok(bounded_json(
            serde_json::to_value(service)?,
            wt_core::MAX_RUN_PASS_TOKENS,
            json!({"error": output_limit()}),
        ));
    }
    if args.cmd.is_empty() {
        return Err(error(
            ErrorCode::InvalidArgs,
            "Provide a command after -- or select --service",
        ));
    }
    let mut cmd = String::new();
    for arg in &args.cmd {
        if !cmd.is_empty() {
            cmd.push(' ');
        }
        cmd.push_str(&shell_quote(arg));
    }
    let run_id = nonce();
    let redactions = recipe.redactions(&record.path)?;
    let mut result = wt_exec::run_in_workspace_with_redactions(
        RunOptions {
            cwd: record.path,
            cmd,
            run_id: run_id.clone(),
        },
        &redactions,
    )?;
    if let Some(fingerprint) = &result.fingerprint {
        result.same_as = repo
            .store
            .find_last_by_fingerprint(&record.id, fingerprint)?
            .map(|(id, _)| id);
        result.repeat_count = Some(
            repo.store
                .record_run(&record.id, &run_id, Some(fingerprint))?
                .1,
        );
        while wt_core::estimate_tokens(&serde_json::to_string(&result)?)
            > wt_core::MAX_RUN_FAIL_TOKENS
        {
            if result.errors.pop().is_none() {
                break;
            }
            result.truncated = true;
            result.cursor = Some(0);
        }
    } else {
        repo.store.record_run(&record.id, &run_id, None)?;
    }
    let budget = if result.ok {
        wt_core::MAX_RUN_PASS_TOKENS
    } else {
        wt_core::MAX_RUN_FAIL_TOKENS
    };
    let fallback = json!({"ok": result.ok, "exit": result.exit, "truncated": true,
                          "error": output_limit()});
    Ok(bounded_json(
        serde_json::to_value(result)?,
        budget,
        fallback,
    ))
}

fn valid_env_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    bytes
        .next()
        .is_some_and(|byte| byte.is_ascii_alphabetic() || byte == b'_')
        && bytes.all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

fn inspect_common_dir(root: &Path) -> WtResult<PathBuf> {
    let metadata = root.join(".git");
    if metadata.is_dir() {
        return Ok(metadata);
    }
    let gitfile = fs::read_to_string(&metadata)?;
    let Some(gitdir) = gitfile
        .trim_end_matches(['\r', '\n'])
        .strip_prefix("gitdir: ")
    else {
        return wt_sys::git_common_dir(root);
    };
    let gitdir = root.join(gitdir);
    match fs::read_to_string(gitdir.join("commondir")) {
        Ok(common) => Ok(gitdir.join(common.trim_end_matches(['\r', '\n']))),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(gitdir),
        Err(err) => Err(err.into()),
    }
}

pub fn inspect(args: &Inspect) -> WtResult<Value> {
    let path = workspace_path(args.workspace.as_deref())?;
    let root = path.ancestors().find(|parent| parent.join(".git").exists());
    let cached = match root {
        Some(root) => {
            check_runtime_paths(root)?;
            wt_store::read_state_file(root)?.filter(|state| state.path == root)
        }
        None => None,
    };
    let mut state = match cached {
        Some(state) => state,
        None => {
            let (repo, record) = locate(Some(&path))?;
            make_state(&repo, &record)?
        }
    };
    if let Some(log) = &args.log {
        if !component(log) {
            return Err(error(ErrorCode::InvalidArgs, "Invalid log ID"));
        }
        let file =
            ensure_contained_in_repo(&state.path, &PathBuf::from(format!(".wt/logs/{log}.log")))?;
        let page = wt_exec::read_log_page(&file, args.cursor, 25)?;
        let mut secrets = wt_exec::load_env_file(&state.path.join(".env.wt"))?
            .into_values()
            .filter(|value| !value.is_empty())
            .collect::<Vec<_>>();
        secrets.sort_unstable_by_key(|value| std::cmp::Reverse(value.len()));
        let mut lines = page
            .lines
            .into_iter()
            .map(|mut line| {
                for secret in &secrets {
                    line = line.replace(secret, "[REDACTED]");
                }
                line
            })
            .collect::<Vec<_>>();
        let mut cursor = page.next_cursor;
        let mut truncated = !page.eof || page.truncated;
        loop {
            let payload = json!({ "lines": lines, "cursor": cursor, "truncated": truncated });
            if wt_core::estimate_tokens(&payload.to_string()) <= wt_core::MAX_RUN_FAIL_TOKENS {
                return Ok(bounded_json(
                    payload,
                    wt_core::MAX_RUN_FAIL_TOKENS,
                    json!({"truncated": true}),
                ));
            }
            truncated = true;
            if lines.len() > 1 {
                lines.pop();
                cursor = Some(args.cursor.saturating_add(lines.len()));
            } else if let Some(line) = lines.first_mut() {
                let half = line
                    .char_indices()
                    .nth(line.chars().count() / 2)
                    .map_or(0, |(index, _)| index);
                line.truncate(half);
            }
        }
    }
    if state.status == ProvisionStatus::Ready && provision_inputs_changed(&state.path) {
        mark_stale(&mut state);
    }
    let common = inspect_common_dir(&state.path)?;
    let services = Store::open_existing(&common.join("wt/state.sqlite3"))?
        .map(|store| -> WtResult<_> {
            let Some(record) = store.find_by_path(&state.path)? else {
                return Ok(Vec::new());
            };
            Ok(store
                .services(&record.id)?
                .into_iter()
                .map(|mut service| {
                    service.healthy = service_is_alive(&service);
                    service
                })
                .collect())
        })
        .transpose()?
        .unwrap_or_default();
    let mut output = InspectOutput {
        id: state.id,
        cwd: state.path,
        branch: state.branch,
        ready: state.status == ProvisionStatus::Ready,
        status: state.status,
        deps: state.deps,
        ports: state.ports,
        urls: state.urls,
        services,
        verify: state.verify,
        instructions: state.instructions,
        last_error: state.last_error,
    };
    while wt_core::estimate_tokens(&serde_json::to_string(&output)?) > wt_core::MAX_INSPECT_TOKENS {
        if output.instructions.pop().is_some()
            || output.verify.take().is_some()
            || output.urls.pop_last().is_some()
            || output.ports.pop_last().is_some()
            || output.services.pop().is_some()
        {
            continue;
        }
        break;
    }
    let fallback = json!({"ready": output.ready, "status": output.status,
                         "deps": output.deps, "last_error": output_limit()});
    Ok(bounded_json(
        serde_json::to_value(output)?,
        wt_core::MAX_INSPECT_TOKENS,
        fallback,
    ))
}

pub fn port_map(repo: &Repo) -> WtResult<BTreeMap<String, BTreeMap<String, u16>>> {
    repo.store
        .list_workspaces()?
        .into_iter()
        .map(|record| {
            Ok((
                record.id.clone(),
                wt_store::get_ports(&repo.store, &record.id)?,
            ))
        })
        .collect()
}

pub(crate) fn service_is_alive(service: &wt_core::ServiceState) -> bool {
    wt_exec::is_process_alive(service.pid)
        && wt_exec::process_pgid(service.pid) == Some(service.pgid)
}

pub(crate) fn stop_service(service: &wt_core::ServiceState, grace: Duration) -> WtResult<()> {
    if service_is_alive(service) {
        let result = wt_exec::stop_owned_service(service.pid, service.pgid, grace);
        if service_is_alive(service) {
            result?;
        }
    }
    Ok(())
}
