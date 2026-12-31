#![cfg(unix)]

use std::fs::{self, File, FileTimes};
use std::os::fd::AsRawFd;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use wt_core::{CachePruneReport, DependencyStrategy, DepsState, WorktreeConfig};
use wt_sys::deps::dependency_targets;
use wt_sys::{
    DetectedPackageManager, compute_workspace_provision_digest, dependency_targets_with_adapters,
    detect_repo_recipe, provision_deps_with_outcome, prune_dep_cache,
};

const FIXTURE: &str = "WT_SYS_CACHE_FIXTURE";

fn with_fake_tools(test: &str, run: impl FnOnce(&Path)) {
    if let Some(root) = std::env::var_os(FIXTURE) {
        run(Path::new(&root));
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let bin = root.join("bin");
    fs::create_dir(&bin).unwrap();
    let script = r#"#!/bin/sh
set -eu
program=${0##*/}
printf '%s %s %s\n' "$program" "${PWD##*/}" "$*" >> "$WT_SYS_CACHE_FIXTURE/commands"
case "$program:$1" in
    node:-p) printf '22.0.0:127\n' ;;
    npm:--version) printf '10.0.0\n' ;;
    yarn:--version) printf '4.0.0\n' ;;
    npm:ci|yarn:install)
        if [ -f fail-install ]; then
            printf 'credentials=do-not-disclose\n' >&2
            exit 17
        fi
        case "${PWD##*/}" in parallel-*) sleep 0.25 ;; esac
        mkdir -p packages/api/node_modules
        printf 'nested' > packages/api/node_modules/pkg
        if [ "$program" = npm ]; then
            mkdir -p node_modules/pkg/node_modules
            printf 'root' > node_modules/pkg/file
        fi
        ;;
    *) exit 1 ;;
esac
"#;
    for name in ["npm", "yarn", "node"] {
        let path = bin.join(name);
        fs::write(&path, script).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", test])
        .env(FIXTURE, &root)
        .env(
            "PATH",
            std::env::join_paths([bin.as_path(), Path::new("/bin")]).unwrap(),
        )
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            assert!(status.success(), "{test} exited with {status}");
            break;
        }
        if Instant::now() >= deadline {
            child.kill().unwrap();
            child.wait().unwrap();
            panic!("{test} exceeded its 20-second deadline");
        }
        thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn skipped_adapters_do_not_probe_or_require_sparse_directories() {
    with_fake_tools(
        "skipped_adapters_do_not_probe_or_require_sparse_directories",
        |root| {
            fs::write(root.join("package-lock.json"), b"root lockfile").unwrap();
            for root_adapter in ["[deps.npm]", "[deps.root-app]\nmanager = 'npm'"] {
                let config = WorktreeConfig::from_toml_str(&format!(
                    "{root_adapter}\nstrategy = 'skip'\nrun = 'npm ci'\n\
                 [deps.excluded]\nmanager = 'yarn'\ndir = 'apps/excluded'\nstrategy = 'skip'"
                ))
                .unwrap();
                assert!(dependency_targets(root, Some(&config)).unwrap().is_empty());
                let summary = detect_repo_recipe(root, Some(&config)).unwrap();
                assert_eq!(summary.pkg_manager.as_deref(), Some("npm"));
                assert_eq!(
                    compute_workspace_provision_digest(root, Some(&config)).unwrap(),
                    summary.cache_key
                );
                assert!(!root.join("commands").exists());
            }
        },
    );
}

#[test]
fn named_dependency_targets_use_their_configured_managers() {
    with_fake_tools(
        "named_dependency_targets_use_their_configured_managers",
        |root| {
            fs::write(root.join("package-lock.json"), b"root lockfile").unwrap();
            for target in ["admin", "frontend"] {
                let dir = root.join("apps").join(target);
                fs::create_dir_all(&dir).unwrap();
                fs::write(dir.join("package-lock.json"), target).unwrap();
            }
            let config = WorktreeConfig::from_toml_str(
                "[deps.npm]\nstrategy = 'skip'\n\
             [deps.frontend]\nmanager = 'npm'\ndir = 'apps/frontend'\n\
             [deps.admin]\nmanager = 'npm'\ndir = 'apps/admin'",
            )
            .unwrap();
            let targets = dependency_targets_with_adapters(root, Some(&config)).unwrap();
            assert_eq!(targets.len(), 2);
            for (target, name) in targets.iter().zip(["admin", "frontend"]) {
                assert_eq!(target.manager, DetectedPackageManager::Npm);
                assert_eq!(target.dir, root.join("apps").join(name));
                let adapter = target.adapter.unwrap();
                assert_eq!(adapter.strategy, DependencyStrategy::Auto);
                assert_eq!(adapter, &config.deps[name]);
            }
            let digest = compute_workspace_provision_digest(root, Some(&config)).unwrap();
            assert_eq!(
                fs::read_to_string(root.join("commands")).unwrap(),
                "node admin -p process.versions.node + ':' + process.versions.modules\n\
             npm admin --version\n\
             node frontend -p process.versions.node + ':' + process.versions.modules\n\
             npm frontend --version\n"
            );
            fs::write(root.join("apps/frontend/package-lock.json"), b"changed").unwrap();
            assert_ne!(
                compute_workspace_provision_digest(root, Some(&config)).unwrap(),
                digest
            );
            for target in targets {
                let outcome =
                    provision_deps_with_outcome(&target.dir, target.manager, &root.join("cache"))
                        .unwrap();
                assert_eq!(outcome.state, DepsState::Installed);
                assert!(target.dir.join("node_modules/pkg/file").is_file());
            }
        },
    );
}

fn workspace(root: &Path, name: &str, manager: DetectedPackageManager) -> PathBuf {
    let dir = root.join(name);
    fs::create_dir(&dir).unwrap();
    fs::write(dir.join(manager.lockfiles()[0]), b"workspace lockfile").unwrap();
    dir
}

fn cache_entry(cache: &Path) -> PathBuf {
    let mut entries = fs::read_dir(cache)
        .unwrap()
        .map(Result::unwrap)
        .filter(|entry| entry.file_type().unwrap().is_dir());
    let entry = entries.next().unwrap().path();
    assert!(entries.next().is_none());
    entry
}

#[test]
fn npm_cache_is_single_flight_and_repairs_broken_entries() {
    with_fake_tools(
        "npm_cache_is_single_flight_and_repairs_broken_entries",
        |root| {
            let manager = DetectedPackageManager::Npm;
            let cache = root.join("cache");
            let run = |name| {
                let workspace = workspace(root, name, manager);
                provision_deps_with_outcome(&workspace, manager, &cache)
                    .unwrap()
                    .state
            };
            let barrier = std::sync::Barrier::new(2);
            let (first, second) = thread::scope(|scope| {
                let first = scope.spawn(|| {
                    barrier.wait();
                    run("parallel-first")
                });
                barrier.wait();
                let second = run("parallel-second");
                (first.join().unwrap(), second)
            });
            assert!(matches!(
                (first, second),
                (DepsState::Cloned, DepsState::Installed)
                    | (DepsState::Installed, DepsState::Cloned)
            ));
            let installs = || {
                fs::read_to_string(root.join("commands"))
                    .unwrap()
                    .lines()
                    .filter(|line| line.ends_with(" ci"))
                    .count()
            };
            assert_eq!(installs(), 1);
            let entry = cache_entry(&cache);
            assert!(entry.with_extension("lock").is_file());
            let manifest = entry.join(".wt-cache-manifest.json");
            let value: serde_json::Value =
                serde_json::from_slice(&fs::read(&manifest).unwrap()).unwrap();
            assert_eq!(value["version"], 1);
            assert_eq!(
                value["node_modules"],
                serde_json::json!(["node_modules", "packages/api/node_modules"])
            );
            for ws in ["parallel-first", "parallel-second"] {
                assert_eq!(
                    fs::read(root.join(ws).join("node_modules/pkg/file")).unwrap(),
                    b"root"
                );
                assert_eq!(
                    fs::read(root.join(ws).join("packages/api/node_modules/pkg")).unwrap(),
                    b"nested"
                );
            }
            fs::write(
                root.join("parallel-second/packages/api/node_modules/pkg"),
                b"changed",
            )
            .unwrap();
            assert_eq!(
                fs::read(entry.join("packages/api/node_modules/pkg")).unwrap(),
                b"nested"
            );
            let marker = entry.join(".wt-last-used");
            let stale = SystemTime::now() - Duration::from_secs(60);
            set_mtime(&marker, stale);
            assert_eq!(run("warm"), DepsState::Cloned);
            assert!(fs::metadata(marker).unwrap().modified().unwrap() > stale);
            assert_eq!(installs(), 1);

            fs::remove_dir_all(entry.join("packages/api/node_modules")).unwrap();
            assert_eq!(run("repair-missing-directory"), DepsState::Installed);
            assert_eq!(
                fs::read(entry.join("packages/api/node_modules/pkg")).unwrap(),
                b"nested"
            );
            fs::remove_file(&manifest).unwrap();
            assert_eq!(run("repair-missing-manifest"), DepsState::Installed);
            fs::write(&manifest, b"malformed JSON").unwrap();
            assert_eq!(run("repair-malformed"), DepsState::Installed);
            fs::write(
                &manifest,
                br#"{"version":1,"node_modules":["../node_modules"]}"#,
            )
            .unwrap();
            assert_eq!(run("repair-traversal"), DepsState::Installed);
            assert_eq!(run("repaired-warm"), DepsState::Cloned);
            assert_eq!(installs(), 5);
        },
    );
}

#[test]
fn yarn_caches_nested_only_installs_and_redacts_errors() {
    with_fake_tools(
        "yarn_caches_nested_only_installs_and_redacts_errors",
        |root| {
            let cache = root.join("cache");
            let manager = DetectedPackageManager::Yarn;
            let cold = workspace(root, "cold", manager);
            let warm = workspace(root, "warm", manager);
            assert_eq!(
                provision_deps_with_outcome(&cold, manager, &cache)
                    .unwrap()
                    .state,
                DepsState::Installed
            );
            assert_eq!(
                provision_deps_with_outcome(&warm, manager, &cache)
                    .unwrap()
                    .state,
                DepsState::Cloned
            );
            assert!(!warm.join("node_modules").exists());
            assert_eq!(
                fs::read(warm.join("packages/api/node_modules/pkg")).unwrap(),
                b"nested"
            );
            let failed = workspace(root, "failed", manager);
            fs::write(failed.join(manager.lockfiles()[0]), b"different lockfile").unwrap();
            fs::write(failed.join("fail-install"), []).unwrap();
            let error = provision_deps_with_outcome(&failed, manager, &cache)
                .unwrap_err()
                .to_string();
            assert!(
                error.contains("yarn") && error.contains("17") && error.contains("provision.log")
            );
            assert!(!error.contains("credentials") && !error.contains("do-not-disclose"));
            let commands = fs::read_to_string(root.join("commands")).unwrap();
            assert!(commands.contains("yarn cold install --immutable\n"));
            assert!(!commands.contains("yarn warm install"));
        },
    );
}

fn set_mtime(path: &Path, time: SystemTime) {
    File::open(path)
        .unwrap()
        .set_times(FileTimes::new().set_modified(time))
        .unwrap();
}

#[test]
fn prune_cache_honors_locks_age_size_and_exact_cap() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    assert_eq!(
        prune_dep_cache(Some(&root.join("missing")), 0, 0).unwrap(),
        CachePruneReport::default()
    );
    let now = SystemTime::now();
    let add = |name, size, hours: u64| {
        let dir = root.join(name);
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("data"), vec![0; size]).unwrap();
        set_mtime(&dir, now - Duration::from_secs(hours * 3600));
        dir
    };
    add("old", 10, 120);
    add("middle", 20, 2);
    let recent = add("recent", 30, 120);
    let marker = recent.join(".wt-last-used");
    fs::write(&marker, []).unwrap();
    set_mtime(&marker, now - Duration::from_secs(3600));
    set_mtime(&recent, now - Duration::from_secs(120 * 3600));
    add(".stage-old", 4, 2);
    let recent_stage = add(".stage-fresh", 5, 0);
    let active_stage = add(".stage-active", 6, 2);
    let active = File::create(root.join("active.lock")).unwrap();
    assert_eq!(unsafe { libc::flock(active.as_raw_fd(), libc::LOCK_EX) }, 0);

    assert_eq!(
        prune_dep_cache(Some(root), 30, 2).unwrap(),
        CachePruneReport {
            removed_entries: 2,
            removed_staging: 1,
            reclaimed_bytes: 34
        }
    );
    assert!(recent.exists() && recent_stage.exists() && active_stage.exists());
    assert_eq!(
        prune_dep_cache(Some(root), 30, 2).unwrap(),
        CachePruneReport::default()
    );

    let recent_lock = File::create(root.join("recent.lock")).unwrap();
    assert_eq!(
        unsafe { libc::flock(recent_lock.as_raw_fd(), libc::LOCK_EX) },
        0
    );
    assert_eq!(
        prune_dep_cache(Some(root), 0, 0).unwrap(),
        CachePruneReport {
            removed_entries: 0,
            removed_staging: 1,
            reclaimed_bytes: 5
        }
    );
    assert!(recent.exists() && active_stage.exists());
    drop((active, recent_lock));
    assert_eq!(
        prune_dep_cache(Some(root), 0, 0).unwrap(),
        CachePruneReport {
            removed_entries: 1,
            removed_staging: 1,
            reclaimed_bytes: 36
        }
    );
    assert!(!recent.exists() && !active_stage.exists());
    assert!(root.join("active.lock").is_file() && root.join("recent.lock").is_file());
}
