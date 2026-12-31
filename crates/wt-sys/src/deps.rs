use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use sha2::{Digest, Sha256};
use wt_core::config::{ensure_contained_in_repo, validate_relative_pattern};
use wt_core::{
    DependencyAdapterConfig, DependencyStrategy, DepsState, ErrorCode, RecipeSummary,
    StructuredError, WorktreeConfig, WtError, WtResult,
};

use crate::apfs::exclude_from_time_machine;

mod cache;
pub use cache::prune_dep_cache;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DetectedPackageManager {
    Pnpm,
    Bun,
    Npm,
    Yarn,
    Uv,
    Cargo,
    None,
}

use DetectedPackageManager::{Bun, Cargo, Npm, Pnpm, Uv, Yarn};

impl DetectedPackageManager {
    pub const ALL: [Self; 6] = [Pnpm, Bun, Npm, Yarn, Uv, Cargo];

    pub fn name(self) -> Option<&'static str> {
        match self {
            Pnpm => Some("pnpm"),
            Bun => Some("bun"),
            Npm => Some("npm"),
            Yarn => Some("yarn"),
            Uv => Some("uv"),
            Cargo => Some("cargo"),
            Self::None => Option::None,
        }
    }

    pub fn lockfiles(self) -> &'static [&'static str] {
        match self {
            Pnpm => &["pnpm-lock.yaml"],
            Bun => &["bun.lock", "bun.lockb"],
            Npm => &["npm-shrinkwrap.json", "package-lock.json"],
            Yarn => &["yarn.lock"],
            Uv => &["uv.lock"],
            Cargo => &["Cargo.lock"],
            Self::None => &[],
        }
    }
}

fn hash_parts<'a>(parts: impl IntoIterator<Item = &'a [u8]>) -> String {
    let mut hash = Sha256::new();
    for part in parts {
        hash.update((part.len() as u64).to_be_bytes());
        hash.update(part);
    }
    format!("{:x}", hash.finalize())
}

pub fn compute_dep_cache_key(
    lockfile_bytes: &[u8],
    runtime_abi: &str,
    arch: &str,
    pm_version: &str,
    install_config_bytes: &[u8],
) -> String {
    hash_parts([
        lockfile_bytes,
        runtime_abi.as_bytes(),
        arch.as_bytes(),
        pm_version.as_bytes(),
        install_config_bytes,
    ])
}

pub fn default_dep_cache_root() -> PathBuf {
    default_cache_base().join("deps")
}

pub fn default_build_cache_root() -> PathBuf {
    default_cache_base().join("build")
}

fn default_cache_base() -> PathBuf {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let base = if cfg!(target_os = "macos") {
        home.map(|path| path.join("Library/Caches"))
    } else {
        std::env::var_os("XDG_CACHE_HOME")
            .map(PathBuf::from)
            .or_else(|| home.map(|path| path.join(".cache")))
    };
    base.unwrap_or_else(std::env::temp_dir).join("wt")
}

/// Creates Time-Machine-excluded shared build cache directories for enabled `[cache]` entries
/// and returns the environment variables to inject into `.env.wt`.
pub fn prepare_build_cache_env(
    repo_id: &str,
    cache: &wt_core::CacheConfig,
    cache_root: Option<&Path>,
) -> WtResult<std::collections::BTreeMap<String, String>> {
    let mut env = std::collections::BTreeMap::new();
    if !cache.turbo && !cache.sccache && !cache.go_build {
        return Ok(env);
    }
    if repo_id.is_empty() {
        return Err(WtError::structured(StructuredError::new(
            ErrorCode::InvalidArgs,
            "repo_id for build cache must not be empty",
        )));
    }
    let repo_key = &hash_parts([repo_id.as_bytes()])[..16];
    let root = cache_root
        .map(Path::to_path_buf)
        .unwrap_or_else(default_build_cache_root)
        .join(repo_key);
    let ensure_dir = |name: &str| -> WtResult<String> {
        let dir = root.join(name);
        fs::create_dir_all(&dir)?;
        exclude_disposable_dir(&dir);
        dir.to_str()
            .map(str::to_owned)
            .ok_or_else(|| io::Error::other("build cache path must be valid UTF-8").into())
    };
    if cache.turbo {
        env.insert("TURBO_CACHE_DIR".into(), ensure_dir("turbo")?);
    }
    if cache.sccache {
        env.insert("SCCACHE_DIR".into(), ensure_dir("sccache")?);
        if executable_on_path("sccache") {
            env.insert("RUSTC_WRAPPER".into(), "sccache".into());
        }
    }
    if cache.go_build {
        env.insert("GOCACHE".into(), ensure_dir("go-build")?);
    }
    Ok(env)
}

fn executable_on_path(program: &str) -> bool {
    let Some(paths) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&paths).any(|dir| {
        let candidate = dir.join(program);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::metadata(&candidate)
                .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
        }
        #[cfg(not(unix))]
        {
            candidate.is_file()
        }
    })
}

pub fn detect_package_manager(repo_root: &Path) -> DetectedPackageManager {
    DetectedPackageManager::ALL
        .into_iter()
        .find(|pm| {
            pm.lockfiles()
                .iter()
                .any(|name| repo_root.join(name).is_file())
        })
        .unwrap_or_else(|| {
            if repo_root.join("Cargo.toml").is_file() {
                Cargo
            } else {
                DetectedPackageManager::None
            }
        })
}

/// Resolve an adapter directory before reading inputs or running tools in it.
pub fn resolve_dependency_dir(root: &Path, dir: &str) -> WtResult<PathBuf> {
    validate_relative_pattern(dir)?;
    let path = ensure_contained_in_repo(root, Path::new(dir))?;
    if path == root.canonicalize()? || !path.is_dir() {
        return Err(WtError::structured(StructuredError::new(
            ErrorCode::PathEscape,
            format!("dependency dir must be a subdirectory of the checkout: {dir}"),
        )));
    }
    Ok(path)
}

pub fn dependency_targets(
    root: &Path,
    config: Option<&WorktreeConfig>,
) -> WtResult<Vec<(DetectedPackageManager, PathBuf)>> {
    Ok(dependency_targets_with_adapters(root, config)?
        .into_iter()
        .map(|target| (target.manager, target.dir))
        .collect())
}

#[derive(Debug)]
pub struct DependencyTarget<'a> {
    pub manager: DetectedPackageManager,
    pub dir: PathBuf,
    pub adapter: Option<&'a DependencyAdapterConfig>,
}

/// Dependency targets eligible for provisioning, with the adapter that selected each target.
pub fn dependency_targets_with_adapters<'a>(
    root: &Path,
    config: Option<&'a WorktreeConfig>,
) -> WtResult<Vec<DependencyTarget<'a>>> {
    Ok(configured_targets(root, config)?
        .into_iter()
        .filter(|target| {
            target
                .adapter
                .is_none_or(|adapter| adapter.strategy != DependencyStrategy::Skip)
        })
        .collect())
}

fn adapter_dir(
    root: &Path,
    dir: &str,
    adapter: &DependencyAdapterConfig,
) -> WtResult<Option<PathBuf>> {
    match resolve_dependency_dir(root, dir) {
        Ok(path) => Ok(Some(path)),
        Err(WtError::Io(err))
            if err.kind() == io::ErrorKind::NotFound
                && adapter.strategy == DependencyStrategy::Skip =>
        {
            Ok(None)
        }
        Err(err) => Err(err),
    }
}

fn configured_targets<'a>(
    root: &Path,
    config: Option<&'a WorktreeConfig>,
) -> WtResult<Vec<DependencyTarget<'a>>> {
    let mut targets = Vec::new();
    let root_pm = detect_package_manager(root);
    let adapters = config.map(|config| &config.deps);
    if let Some(name) = root_pm.name() {
        let adapter = adapters
            .and_then(|adapters| adapters.get(name))
            .filter(|adapter| adapter.resolved_manager(name) == name)
            .or_else(|| {
                adapters.into_iter().flatten().find_map(|(key, adapter)| {
                    (adapter.dir.is_none() && adapter.resolved_manager(key) == name)
                        .then_some(adapter)
                })
            });
        if adapter.is_none_or(|adapter| adapter.dir.is_none()) {
            targets.push(DependencyTarget {
                manager: root_pm,
                dir: root.to_path_buf(),
                adapter,
            });
        }
    }
    for (key, adapter) in adapters.into_iter().flatten() {
        let Some(dir) = &adapter.dir else { continue };
        let Some(manager) = DetectedPackageManager::ALL
            .into_iter()
            .find(|pm| pm.name() == Some(adapter.resolved_manager(key)))
        else {
            continue;
        };
        if let Some(dir) = adapter_dir(root, dir, adapter)? {
            targets.push(DependencyTarget {
                manager,
                dir,
                adapter: Some(adapter),
            });
        }
    }
    Ok(targets)
}

fn invoke(ws_dir: &Path, program: &str, args: &[&str]) -> WtResult<std::process::Output> {
    Ok(Command::new(program)
        .args(args)
        .current_dir(ws_dir)
        // Prevent JS prepare scripts (husky / monorepo hook installers) from
        // overwriting or rejecting wt's managed core.hooksPath during provisioning.
        .env("HUSKY", "0")
        .stdin(Stdio::null())
        .output()?)
}

fn succeeded(program: &str, output: std::process::Output) -> WtResult<()> {
    if output.status.success() {
        Ok(())
    } else {
        Err(io::Error::other(format!(
            "{program} exited with {}. See .wt/provision.log.",
            output.status
        ))
        .into())
    }
}

const INSTALL_CONFIG_FILES: &[&str] = &[
    ".npmrc",
    ".yarnrc.yml",
    "package.json",
    "pyproject.toml",
    "Cargo.toml",
    "bunfig.toml",
    "uv.toml",
];

fn file_inputs(root: &Path, names: &[&str]) -> WtResult<Vec<Vec<u8>>> {
    let mut inputs = Vec::new();
    for name in names {
        match fs::read(root.join(name)) {
            Ok(bytes) => inputs.extend([name.as_bytes().to_vec(), bytes]),
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err.into()),
        }
    }
    Ok(inputs)
}

fn tool_version(root: &Path, program: &str) -> Option<String> {
    let output = invoke(root, program, &["--version"]).ok()?;
    if !output.status.success() {
        return None;
    }
    [&output.stdout, &output.stderr]
        .into_iter()
        .filter_map(|bytes| std::str::from_utf8(bytes).ok())
        .map(str::trim)
        .find(|version| !version.is_empty())
        .map(str::to_owned)
}

fn node_abi(root: &Path) -> Option<String> {
    invoke(
        root,
        "node",
        &[
            "-p",
            "process.versions.node + ':' + process.versions.modules",
        ],
    )
    .ok()
    .filter(|output| output.status.success())
    .and_then(|output| String::from_utf8(output.stdout).ok())
    .map(|version| version.trim().to_owned())
    .filter(|version| !version.is_empty())
}

struct DependencyIdentity {
    cache_key: Option<String>,
    digest: String,
    pm_version: Option<String>,
}

fn encode_probe(probe: Option<&str>) -> String {
    match probe {
        Some(value) => format!("ok:{value}"),
        None => "missing".to_owned(),
    }
}

fn dependency_identity(
    root: &Path,
    pm: DetectedPackageManager,
    program: &str,
) -> WtResult<DependencyIdentity> {
    let runtime_abi = match pm {
        Npm | Yarn => node_abi(root),
        Uv => tool_version(root, "python3"),
        Cargo => tool_version(root, "rustc"),
        _ => tool_version(root, "node"),
    };
    let pm_version = tool_version(root, program);
    let lockfiles = file_inputs(root, pm.lockfiles())?;
    let install_config = file_inputs(root, INSTALL_CONFIG_FILES)?;
    let lockfiles = hash_parts(lockfiles.iter().map(Vec::as_slice));
    let install_config = hash_parts(
        [program.as_bytes()]
            .into_iter()
            .chain(install_config.iter().map(Vec::as_slice)),
    );
    let encoded_runtime = encode_probe(runtime_abi.as_deref());
    let encoded_pm = encode_probe(pm_version.as_deref());
    let digest = compute_dep_cache_key(
        lockfiles.as_bytes(),
        &encoded_runtime,
        std::env::consts::ARCH,
        &encoded_pm,
        install_config.as_bytes(),
    );
    Ok(DependencyIdentity {
        cache_key: (runtime_abi.is_some() && pm_version.is_some()).then(|| digest.clone()),
        digest,
        pm_version,
    })
}

#[derive(Debug)]
pub struct ProvisionOutcome {
    pub state: DepsState,
    pub cross_volume_fallback: bool,
}

impl From<DepsState> for ProvisionOutcome {
    fn from(state: DepsState) -> Self {
        Self {
            state,
            cross_volume_fallback: false,
        }
    }
}

/// Requires execution trust. The legacy recipe key is retained for API compatibility.
pub fn provision_deps(
    ws_dir: &Path,
    pm: DetectedPackageManager,
    cache_root: &Path,
    _recipe_key: &str,
) -> WtResult<DepsState> {
    let outcome = provision_deps_with_outcome(ws_dir, pm, cache_root)?;
    if outcome.cross_volume_fallback {
        use std::io::Write;
        let _ = writeln!(
            io::stderr(),
            "E_CROSS_VOLUME: copied dependencies after clone fallback"
        );
    }
    Ok(outcome.state)
}

/// Requires execution trust. Returns whether a dependency clone fell back to copying.
pub fn provision_deps_with_outcome(
    ws_dir: &Path,
    pm: DetectedPackageManager,
    cache_root: &Path,
) -> WtResult<ProvisionOutcome> {
    let Some(program) = pm.name() else {
        return Ok(DepsState::Skipped.into());
    };
    match pm {
        Pnpm | Bun => {
            let output = invoke(
                ws_dir,
                program,
                &["install", "--frozen-lockfile", "--offline"],
            )?;
            if !output.status.success() {
                succeeded(
                    program,
                    invoke(ws_dir, program, &["install", "--frozen-lockfile"])?,
                )?;
            }
            exclude_node_modules(ws_dir);
            Ok(DepsState::Native.into())
        }
        Uv => {
            succeeded(
                program,
                invoke(
                    ws_dir,
                    program,
                    &["sync", "--locked", "--link-mode=clone", "--offline"],
                )
                .and_then(|output| {
                    if output.status.success() {
                        Ok(output)
                    } else {
                        invoke(ws_dir, program, &["sync", "--locked", "--link-mode=clone"])
                    }
                })?,
            )?;
            Ok(DepsState::Native.into())
        }
        Cargo => Ok(DepsState::Native.into()),
        Npm | Yarn => {
            let identity = dependency_identity(ws_dir, pm, program)?;
            provision_node(
                ws_dir,
                pm,
                cache_root,
                identity.cache_key.as_deref(),
                identity.pm_version.as_deref(),
            )
        }
        DetectedPackageManager::None => Ok(DepsState::Skipped.into()),
    }
}

fn exclude_node_modules(ws_dir: &Path) {
    let local = ws_dir.join("node_modules");
    exclude_disposable_dir(&local);
}

fn exclude_disposable_dir(path: &Path) {
    if fs::symlink_metadata(path).is_ok_and(|metadata| metadata.is_dir()) {
        let _ = exclude_from_time_machine(path);
    }
}

fn provision_node(
    ws_dir: &Path,
    pm: DetectedPackageManager,
    cache_root: &Path,
    key: Option<&str>,
    version: Option<&str>,
) -> WtResult<ProvisionOutcome> {
    let Some(key) = key else {
        install_node(ws_dir, pm, version)?;
        return Ok(DepsState::Installed.into());
    };
    fs::create_dir_all(cache_root)?;
    let _lock = cache::lock(cache_root, key, false)?;
    let entry = cache_root.join(key);
    if let Some(cross_volume_fallback) = cache::restore(&entry, ws_dir)? {
        return Ok(ProvisionOutcome {
            state: DepsState::Cloned,
            cross_volume_fallback,
        });
    }
    let pre_existing = cache::existing_node_modules(cache_root, ws_dir)?;
    install_node(ws_dir, pm, version)?;
    Ok(ProvisionOutcome {
        state: DepsState::Installed,
        cross_volume_fallback: cache::populate(cache_root, key, ws_dir, &pre_existing)?,
    })
}

fn install_node(ws_dir: &Path, pm: DetectedPackageManager, version: Option<&str>) -> WtResult<()> {
    let program = pm.name().unwrap();
    if pm == Npm {
        succeeded(program, invoke(ws_dir, program, &["ci"])?)?;
    } else {
        let classic = version.is_none_or(|version| version.starts_with("1."));
        let flag = if classic {
            "--frozen-lockfile"
        } else {
            "--immutable"
        };
        succeeded(program, invoke(ws_dir, program, &["install", flag])?)?;
    }
    exclude_node_modules(ws_dir);
    Ok(())
}

pub fn detect_repo_recipe(
    repo_root: &Path,
    config: Option<&WorktreeConfig>,
) -> WtResult<RecipeSummary> {
    let targets = configured_targets(repo_root, config)?;
    let (pm, recipe_root) = targets
        .first()
        .map_or((DetectedPackageManager::None, repo_root), |target| {
            (target.manager, target.dir.as_path())
        });
    let mut inputs = vec![
        std::env::consts::ARCH.as_bytes().to_vec(),
        serde_json::to_vec(&config)?,
    ];
    let mut package = serde_json::Value::Null;
    let mut instructions = Vec::new();
    for name in [
        ".worktree.toml",
        ".worktreeinclude",
        "package.json",
        "pyproject.toml",
        "Cargo.toml",
        ".npmrc",
        ".yarnrc.yml",
        "bunfig.toml",
        "uv.toml",
        ".node-version",
        ".nvmrc",
        ".python-version",
        "rust-toolchain",
        "rust-toolchain.toml",
        "AGENTS.md",
        "CLAUDE.md",
    ]
    .into_iter()
    .chain(
        [Pnpm, Bun, Npm, Yarn, Uv, Cargo]
            .into_iter()
            .flat_map(|pm| pm.lockfiles().iter().copied()),
    ) {
        let bytes = match fs::read(repo_root.join(name)) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
            Err(err) => return Err(err.into()),
        };
        if name == "package.json" && recipe_root == repo_root {
            package = serde_json::from_slice(&bytes)?;
        }
        if matches!(name, "AGENTS.md" | "CLAUDE.md") {
            instructions.push(name.to_owned());
        }
        inputs.extend([name.as_bytes().to_vec(), bytes]);
    }
    for adapter in config.into_iter().flat_map(|config| config.deps.values()) {
        let Some(dir) = &adapter.dir else { continue };
        let Some(root) = adapter_dir(repo_root, dir, adapter)? else {
            continue;
        };
        inputs.push(dir.as_bytes().to_vec());
        for name in INSTALL_CONFIG_FILES
            .iter()
            .copied()
            .chain(
                DetectedPackageManager::ALL
                    .into_iter()
                    .flat_map(|pm| pm.lockfiles().iter().copied()),
            )
            .chain(adapter.lock.as_deref())
        {
            let path = match ensure_contained_in_repo(repo_root, &Path::new(dir).join(name)) {
                Ok(path) => path,
                Err(WtError::Io(err)) if err.kind() == io::ErrorKind::NotFound => continue,
                Err(err) => return Err(err),
            };
            let bytes = fs::read(path)?;
            if name == "package.json" && root == recipe_root {
                package = serde_json::from_slice(&bytes)?;
            }
            inputs.extend([name.as_bytes().to_vec(), bytes]);
        }
    }
    let verify_cmd = config
        .and_then(|config| config.commands.get("verify").cloned())
        .or_else(|| match pm {
            Cargo => Some("cargo test".into()),
            Uv => Some("uv run pytest".into()),
            _ => {
                let program = pm.name()?;
                ["verify", "test"]
                    .into_iter()
                    .find(|script| package["scripts"][*script].is_string())
                    .map(|script| format!("{program} run {script}"))
            }
        })
        .map(|command| {
            if recipe_root == repo_root
                || config.is_some_and(|config| config.commands.contains_key("verify"))
            {
                return command;
            }
            let root = repo_root
                .canonicalize()
                .unwrap_or_else(|_| repo_root.to_path_buf());
            let dir = recipe_root.strip_prefix(&root).unwrap_or(recipe_root);
            format!(
                "cd './{}' && {command}",
                dir.to_string_lossy().replace('\'', "'\\''")
            )
        });
    Ok(RecipeSummary {
        cache_key: hash_parts(inputs.iter().map(Vec::as_slice)),
        pkg_manager: pm.name().map(str::to_owned),
        verify_cmd,
        instructions,
    })
}

/// Requires execution trust because tool versions are probed in the repository.
pub fn compute_workspace_provision_digest(
    repo_root: &Path,
    config: Option<&WorktreeConfig>,
) -> WtResult<String> {
    let summary = detect_repo_recipe(repo_root, config)?;
    let mut digests = vec![summary.cache_key];
    for target in dependency_targets_with_adapters(repo_root, config)? {
        if target.adapter.is_some_and(|adapter| adapter.run.is_some()) {
            continue;
        }
        let program = target
            .manager
            .name()
            .expect("dependency targets have a package manager");
        digests.push(dependency_identity(&target.dir, target.manager, program)?.digest);
    }
    if digests.len() == 1 {
        return Ok(digests.remove(0));
    }
    Ok(hash_parts(digests.iter().map(String::as_bytes)))
}
