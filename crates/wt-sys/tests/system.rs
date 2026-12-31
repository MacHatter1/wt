use std::fs;
use std::path::Path;
use std::process::Command;

use tempfile::TempDir;
use wt_core::{DepsState, WorktreeConfig};
use wt_sys::*;

fn git(cwd: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(args)
        .env_remove("GIT_DIR")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_WORK_TREE")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}: {}",
        args.join(" "),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

fn repo() -> (TempDir, std::path::PathBuf) {
    let sandbox = tempfile::tempdir().unwrap();
    let repo = sandbox.path().join("repo");
    fs::create_dir(&repo).unwrap();
    git(&repo, &["init", "-b", "main"]);
    git(&repo, &["config", "user.name", "wt test"]);
    git(&repo, &["config", "user.email", "wt@example.invalid"]);
    git(&repo, &["config", "commit.gpgSign", "false"]);
    git(&repo, &["config", "core.hooksPath", ".git/no-hooks"]);
    git(&repo, &["commit", "--allow-empty", "-m", "initial"]);
    (sandbox, repo.canonicalize().unwrap())
}

#[test]
fn git_worktree_lifecycle() {
    let (sandbox, repo) = repo();
    let path = sandbox.path().canonicalize().unwrap().join("with space");
    let branch = format_branch_name("example", "1234");
    worktree_add(&repo, &path, "HEAD", Some(&branch), false).unwrap();
    assert_eq!(repo_root(&path).unwrap(), path);
    assert!(!is_linked_worktree(&repo).unwrap());
    assert!(is_linked_worktree(&path).unwrap());
    assert_eq!(
        git_common_dir(&path).unwrap(),
        git_common_dir(&repo).unwrap()
    );

    let entries = worktree_list_porcelain(&repo).unwrap();
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[1].path, path);
    assert_eq!(
        entries[1].branch.as_deref(),
        Some(format!("refs/heads/{branch}").as_str())
    );
    assert_eq!(entries[1].head, entries[0].head);
    assert!(!entries[1].locked);
    for options in [vec![], vec!["--reason", "workspace in use"]] {
        let mut args = vec!["worktree", "lock"];
        args.extend(options);
        args.push(path.to_str().unwrap());
        git(&repo, &args);
        let entries = worktree_list_porcelain(&repo).unwrap();
        assert!(!entries[0].locked);
        assert!(entries[1].locked);
        git(&repo, &["worktree", "unlock", path.to_str().unwrap()]);
        assert!(!worktree_list_porcelain(&repo).unwrap()[1].locked);
    }
    assert!(!has_unique_commits_beyond(&repo, &branch, "main").unwrap());

    git(&path, &["commit", "--allow-empty", "-m", "work"]);
    assert!(has_unique_commits_beyond(&repo, &branch, "main").unwrap());
    assert!(has_unpushed_commits(&path).unwrap());
    let head = git(&path, &["rev-parse", "HEAD"]);
    let upstream = format!("refs/remotes/origin/{branch}");
    git(&repo, &["update-ref", &upstream, head.trim()]);
    assert!(!has_unpushed_commits(&path).unwrap());
    archive_branch_ref(&repo, &branch, "saved").unwrap();
    assert_eq!(git(&repo, &["rev-parse", "refs/wt/archive/saved"]), head);
    assert!(!is_dirty(&path).unwrap());

    fs::write(path.join(".DS_Store"), b"metadata").unwrap();
    fs::create_dir(path.join("sub")).unwrap();
    fs::write(path.join("sub/.DS_Store"), b"metadata").unwrap();
    assert!(is_dirty(&path).unwrap());
    worktree_remove(&repo, &path, false).unwrap();
    assert!(!path.exists());
    assert_eq!(worktree_list_porcelain(&repo).unwrap().len(), 1);
    delete_branch(&repo, &branch, true).unwrap();

    worktree_add(&repo, &path, "HEAD", None, true).unwrap();
    assert!(worktree_list_porcelain(&repo).unwrap()[1].detached);
    fs::write(path.join("untracked"), b"data").unwrap();
    assert!(worktree_remove(&repo, &path, false).is_err());
    worktree_remove(&repo, &path, true).unwrap();
}

#[test]
fn ignored_untracked_files_preserve_git_paths() {
    let (_sandbox, repo) = repo();
    git(&repo, &["config", "status.showUntrackedFiles", "no"]);
    assert!(list_ignored_untracked_files(&repo).unwrap().is_empty());
    fs::write(repo.join(".gitignore"), "*.local\n/private-db/\n").unwrap();
    fs::write(repo.join("tracked.local"), b"tracked").unwrap();
    git(&repo, &["add", "-f", ".gitignore", "tracked.local"]);
    git(&repo, &["commit", "-m", "track ignored file"]);
    fs::write(repo.join("tracked.local"), b"edited").unwrap();
    fs::write(repo.join("ordinary"), b"untracked").unwrap();
    fs::write(repo.join(".env.local"), b"local config").unwrap();
    fs::write(repo.join("space and\nnewline.local"), b"local data").unwrap();
    fs::create_dir(repo.join("private-db")).unwrap();
    fs::write(repo.join("private-db/data"), b"local database").unwrap();
    let mut ignored = list_ignored_untracked_files(&repo).unwrap();
    ignored.sort_unstable();
    assert_eq!(
        ignored,
        [".env.local", "private-db/", "space and\nnewline.local"]
    );
}

#[test]
fn submodule_ignore_config_cannot_hide_local_edits() {
    let (_submodule_sandbox, source) = repo();
    fs::write(source.join("tracked"), b"original").unwrap();
    git(&source, &["add", "tracked"]);
    git(&source, &["commit", "-m", "add tracked file"]);

    let (_sandbox, repo) = repo();
    let name = "sub module";
    git(
        &repo,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            source.to_str().unwrap(),
            name,
        ],
    );
    git(&repo, &["commit", "-m", "add submodule"]);
    git(&repo, &["config", "submodule.sub module.ignore", "all"]);
    let submodule = repo.join(name);
    assert!(!has_dirty_submodules(&repo).unwrap());
    fs::write(repo.join("ordinary"), b"superproject data").unwrap();
    assert!(!has_dirty_submodules(&repo).unwrap());
    fs::remove_file(repo.join("ordinary")).unwrap();

    fs::write(submodule.join("tracked"), b"edited").unwrap();
    assert!(!is_dirty(&repo).unwrap());
    assert!(has_dirty_submodules(&repo).unwrap());
    git(&submodule, &["add", "tracked"]);
    assert!(has_dirty_submodules(&repo).unwrap());
    git(&submodule, &["reset", "--hard", "HEAD"]);

    fs::write(submodule.join("untracked"), b"new").unwrap();
    assert!(has_dirty_submodules(&repo).unwrap());
    fs::remove_file(submodule.join("untracked")).unwrap();
    assert!(!has_dirty_submodules(&repo).unwrap());
    git(&repo, &["submodule", "deinit", "--", name]);
    assert!(!has_dirty_submodules(&repo).unwrap());
}

#[test]
fn git_excludes_remain_idempotent() {
    let (_sandbox, repo) = repo();
    let common = git_common_dir(&repo).unwrap();
    let exclude = common.join("info/exclude");
    fs::write(&exclude, b"existing").unwrap();
    ensure_info_exclude(&common, &[]).unwrap();
    assert_eq!(fs::read(&exclude).unwrap(), b"existing");
    for _ in 0..2 {
        ensure_info_exclude(&common, &[".env.wt", ".wt/state.json", ".env.wt"]).unwrap();
    }
    assert_eq!(
        fs::read_to_string(exclude).unwrap(),
        "existing\n.env.wt\n.wt/state.json\n"
    );
}

#[test]
fn git_version_boundary() {
    assert!(git_version().unwrap().0 >= 2);
    assert!(!supports_relative_worktrees((2, 47, 9)));
    assert!(supports_relative_worktrees((2, 48, 0)));
}

#[test]
fn clone_tree_is_independent() {
    let sandbox = tempfile::tempdir().unwrap();
    let source = sandbox.path().join("src");
    let dest = sandbox.path().join("dst");
    fs::create_dir_all(source.join("sub")).unwrap();
    fs::write(source.join("sub/data"), b"original").unwrap();
    fs::write(source.join("empty"), b"").unwrap();

    let outcome = clone_path(&source, &dest).unwrap();
    #[cfg(target_os = "macos")]
    assert_eq!(outcome, CloneOutcome::Cloned);
    #[cfg(not(target_os = "macos"))]
    assert_eq!(outcome, CloneOutcome::CopiedCrossVolume);
    assert!(same_volume(&source, &dest).unwrap());
    assert_eq!(fs::read(dest.join("empty")).unwrap(), b"");
    fs::write(dest.join("sub/data"), b"edited").unwrap();
    assert_eq!(fs::read(source.join("sub/data")).unwrap(), b"original");
    assert!(clone_path(&source, &dest).is_err());
    assert!(clone_path(&source, &source.join("recursive")).is_err());
    assert_eq!(fs::read(dest.join("sub/data")).unwrap(), b"edited");
}

#[cfg(unix)]
#[test]
fn trusted_files_reject_escape_at_any_depth() {
    let sandbox = tempfile::tempdir().unwrap();
    let repo = sandbox.path().join("repo");
    let dst = sandbox.path().join("dst");
    fs::create_dir_all(repo.join("config")).unwrap();
    fs::create_dir(&dst).unwrap();
    fs::write(repo.join(".env"), b"allowed").unwrap();
    let outside = sandbox.path().join("secret");
    fs::write(&outside, b"outside").unwrap();
    std::os::unix::fs::symlink(&outside, repo.join("config/.env")).unwrap();

    assert!(clone_trusted_files(&repo, &dst, &[]).unwrap().is_empty());
    for pattern in ["../secret", "/etc/passwd", "config/.env", "config"] {
        let err = clone_trusted_files(&repo, &dst, &[".env".into(), pattern.into()]).unwrap_err();
        assert_eq!(err.to_structured().code, wt_core::ErrorCode::PathEscape);
        assert!(!dst.join(".env").exists());
    }
    assert_eq!(
        clone_trusted_files(&repo, &dst, &[".env*".into()]).unwrap(),
        [Path::new(".env")]
    );
    assert_eq!(fs::read(dst.join(".env")).unwrap(), b"allowed");
}

#[test]
fn dependency_key_sensitive_to_all_inputs() {
    let key = compute_dep_cache_key(b"a", "b", "c", "d", b"e");
    assert_eq!(key.len(), 64);
    for variant in [
        compute_dep_cache_key(b"ab", "", "c", "d", b"e"),
        compute_dep_cache_key(b"f", "b", "c", "d", b"e"),
        compute_dep_cache_key(b"a", "f", "c", "d", b"e"),
        compute_dep_cache_key(b"a", "b", "f", "d", b"e"),
        compute_dep_cache_key(b"a", "b", "c", "f", b"e"),
        compute_dep_cache_key(b"a", "b", "c", "d", b"f"),
    ] {
        assert_ne!(key, variant);
    }
}

#[cfg(unix)]
#[test]
fn node_cache_uses_tool_versions_and_copies_independently() {
    use std::os::unix::fs::PermissionsExt;

    const FIXTURE: &str = "WT_SYS_NODE_FIXTURE";
    if let Some(root) = std::env::var_os(FIXTURE) {
        let root = std::path::PathBuf::from(root);
        let ws = root.join("ws");
        let cache = root.join("cache");
        fs::create_dir(&ws).unwrap();
        fs::write(ws.join("package-lock.json"), b"").unwrap();
        fs::write(ws.join("package.json"), b"{}").unwrap();
        let local = ws.join("node_modules");
        let count_entries = || {
            fs::read_dir(&cache)
                .unwrap()
                .filter(|entry| entry.as_ref().unwrap().file_type().unwrap().is_dir())
                .count()
        };
        let mut previous_digest = None;
        for (index, (npm, node)) in [
            ("10.0.0", "22.0.0:127"),
            ("11.0.0", "22.0.0:127"),
            ("11.0.0", "22.0.0:128"),
        ]
        .into_iter()
        .enumerate()
        {
            fs::write(ws.join("npm-version"), npm).unwrap();
            fs::write(ws.join("node-version"), node).unwrap();
            let digest = compute_workspace_provision_digest(&ws, None).unwrap();
            assert_ne!(previous_digest.as_ref(), Some(&digest));
            previous_digest = Some(digest);
            let pm = DetectedPackageManager::Npm;
            assert_eq!(
                provision_deps(&ws, pm, &cache, "same recipe").unwrap(),
                DepsState::Installed
            );
            assert_eq!(count_entries(), index + 1);
            fs::write(local.join("module"), b"changed").unwrap();
            fs::remove_dir_all(&local).unwrap();
            let outcome = provision_deps_with_outcome(&ws, pm, &cache).unwrap();
            assert_eq!(outcome.state, DepsState::Cloned);
            assert_eq!(outcome.cross_volume_fallback, !cfg!(target_os = "macos"));
            assert_eq!(fs::read(local.join("module")).unwrap(), npm.as_bytes());
            fs::remove_dir_all(&local).unwrap();
        }
        use sha2::{Digest, Sha256};

        let hash_inputs = |parts: &[&[u8]]| {
            let mut hash = Sha256::new();
            for part in parts {
                hash.update((part.len() as u64).to_be_bytes());
                hash.update(part);
            }
            format!("{:x}", hash.finalize())
        };
        let lockfiles = hash_inputs(&[b"package-lock.json", b""]);
        let install_config = hash_inputs(&[b"npm", b"package.json", b"{}"]);
        let pm = DetectedPackageManager::Npm;
        let uncached = root.join("uncached");
        let mut digests = vec![previous_digest.unwrap()];
        for (failed_probe, runtime, manager) in
            [("node", "unknown", "11.0.0"), ("npm", "v22.0.0", "unknown")]
        {
            fs::write(ws.join("fail-probe"), failed_probe).unwrap();
            let digest = compute_workspace_provision_digest(&ws, None).unwrap();
            assert!(!digests.contains(&digest));
            assert_eq!(
                digest,
                compute_workspace_provision_digest(&ws, None).unwrap()
            );
            digests.push(digest);

            let outcome = provision_deps_with_outcome(&ws, pm, &uncached).unwrap();
            assert_eq!(outcome.state, DepsState::Installed);
            assert!(!outcome.cross_volume_fallback);
            assert_eq!(fs::read(local.join("module")).unwrap(), b"11.0.0");
            assert!(!uncached.exists());
            fs::remove_dir_all(&local).unwrap();

            let legacy_key = compute_dep_cache_key(
                lockfiles.as_bytes(),
                runtime,
                std::env::consts::ARCH,
                manager,
                install_config.as_bytes(),
            );
            let legacy = cache.join(legacy_key).join("node_modules");
            fs::create_dir_all(&legacy).unwrap();
            fs::write(legacy.join("module"), b"stale").unwrap();
            let outcome = provision_deps_with_outcome(&ws, pm, &cache).unwrap();
            assert_eq!(outcome.state, DepsState::Installed);
            assert!(!outcome.cross_volume_fallback);
            assert_eq!(fs::read(local.join("module")).unwrap(), b"11.0.0");
            assert_eq!(fs::read(legacy.join("module")).unwrap(), b"stale");
            fs::remove_dir_all(&local).unwrap();
        }
        assert_eq!(count_entries(), 5);

        fs::write(ws.join("fail-probe"), b"node-abi").unwrap();
        for _ in 0..2 {
            let outcome = provision_deps_with_outcome(&ws, pm, &cache).unwrap();
            assert_eq!(outcome.state, DepsState::Installed);
            fs::remove_dir_all(&local).unwrap();
        }
        assert_eq!(count_entries(), 5);
        return;
    }

    let tmp = tempfile::tempdir().unwrap();
    let bin = tmp.path().join("bin");
    fs::create_dir(&bin).unwrap();
    for (name, script) in [
        (
            "npm",
            r#"#!/bin/sh
case "$1" in
    --version) [ "$(cat fail-probe 2>/dev/null)" != npm ] && cat npm-version ;;
    ci) mkdir node_modules && cp npm-version node_modules/module ;;
    *) exit 1 ;;
esac
"#,
        ),
        (
            "node",
            r#"#!/bin/sh
failed_probe=$(cat fail-probe 2>/dev/null)
[ "$failed_probe" != node ] || exit 1
case "$1" in
    -p)
        [ "$2" = "process.versions.node + ':' + process.versions.modules" ] || exit 1
        [ "$failed_probe" != node-abi ] && cat node-version
        ;;
    --version) printf 'v22.0.0\n' ;;
    *) exit 1 ;;
esac
"#,
        ),
        ("tmutil", "#!/bin/sh\nexit 1\n"),
    ] {
        let path = bin.join(name);
        fs::write(&path, script).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let output = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "node_cache_uses_tool_versions_and_copies_independently",
        ])
        .env(FIXTURE, tmp.path())
        .env(
            "PATH",
            std::env::join_paths([bin.as_path(), Path::new("/bin")]).unwrap(),
        )
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn provision_digest_tracks_lockfile_and_package_manifest() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    fs::write(root.join("package-lock.json"), b"").unwrap();
    fs::write(root.join("package.json"), b"{}").unwrap();
    let original = compute_workspace_provision_digest(root, None).unwrap();

    fs::write(root.join("package-lock.json"), b"changed").unwrap();
    let changed_lock = compute_workspace_provision_digest(root, None).unwrap();
    assert_ne!(original, changed_lock);

    fs::write(root.join("package.json"), br#"{"name":"changed"}"#).unwrap();
    let changed_manifest = compute_workspace_provision_digest(root, None).unwrap();
    assert_ne!(changed_lock, changed_manifest);
}

#[test]
fn recipe_tracks_content_and_config() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path();
    fs::write(repo.join("pnpm-lock.yaml"), b"").unwrap();
    fs::write(
        repo.join("package.json"),
        br#"{"scripts":{"test":"vitest"}}"#,
    )
    .unwrap();
    fs::write(repo.join("AGENTS.md"), b"instructions").unwrap();
    let original = detect_repo_recipe(repo, None).unwrap();
    assert_eq!(original.pkg_manager.as_deref(), Some("pnpm"));
    assert_eq!(original.verify_cmd.as_deref(), Some("pnpm run test"));
    assert_eq!(original.instructions, ["AGENTS.md"]);
    assert_eq!(original, detect_repo_recipe(repo, None).unwrap());

    let mut config = WorktreeConfig::default();
    config
        .commands
        .insert("verify".into(), "custom verify".into());
    let configured = detect_repo_recipe(repo, Some(&config)).unwrap();
    assert_ne!(original.cache_key, configured.cache_key);
    assert_eq!(configured.verify_cmd.as_deref(), Some("custom verify"));
    fs::write(repo.join("pnpm-lock.yaml"), b"changed").unwrap();
    assert_ne!(
        original.cache_key,
        detect_repo_recipe(repo, None).unwrap().cache_key
    );
}

#[test]
fn workspace_and_compose_names() {
    let (sandbox, repo) = repo();
    let expected = sandbox
        .path()
        .canonicalize()
        .unwrap()
        .join(".wt/repo.noindex/id");
    assert_eq!(resolve_workspace_root(&repo, "id").unwrap(), expected);
    for id in ["", "../id", "a/b", "id/", "/id"] {
        assert!(resolve_workspace_root(&repo, id).is_err());
    }
    assert_eq!(
        compose_project_name("Repo Example", "ID_9"),
        "repo-example-id_9"
    );
    assert_eq!(compose_project_name("", ""), "wt");
}

#[cfg(unix)]
#[test]
fn command_adapters_with_fixture_executables() {
    use std::os::unix::fs::PermissionsExt;

    let fixture_var = "WT_SYS_TEST_FIXTURE";
    if let Some(root) = std::env::var_os(fixture_var) {
        let root = std::path::PathBuf::from(root);
        assert_eq!(repo_root(&root.join("repo")).unwrap(), root.join("repo"));

        let common = root.join("git $common");
        fs::create_dir(&common).unwrap();
        let compose = root.join("custom.yml");
        fs::write(&compose, "services: {}\n").unwrap();
        let override_path = write_compose_override(&root, &common, &compose).unwrap();
        let value: serde_json::Value =
            serde_json::from_slice(&fs::read(&override_path).unwrap()).unwrap();
        let mount = &value["services"]["app"]["volumes"][0];
        assert_eq!(mount["source"], common.to_str().unwrap().replace('$', "$$"));
        assert_eq!(mount["read_only"], true);

        let compose_config = WorktreeConfig::from_toml_str(
            "[compose]\nfile = 'custom.yml'\nproject = 'configured-project'",
        )
        .unwrap()
        .compose
        .unwrap();
        let project = resolve_compose_project(&compose_config, "repo", "id");
        compose_down(&root, &project, false).unwrap();
        let default = resolve_compose_project(&wt_core::ComposeConfig::default(), "repo", "id");
        compose_down(&root, &default, true).unwrap();

        for pm in [
            DetectedPackageManager::Pnpm,
            DetectedPackageManager::Bun,
            DetectedPackageManager::Uv,
        ] {
            assert_eq!(
                provision_deps(&root, pm, &root, "").unwrap(),
                DepsState::Native
            );
        }

        let recorded = fs::read_to_string(root.join("commands")).unwrap();
        let expected = format!(
            "docker compose -f {} config --services\n\
             docker compose -p configured-project-id -f {} -f {} down\n\
             docker compose -p repo-id -f {} -f {} down -v\n\
             pnpm install --frozen-lockfile --offline\n\
             pnpm install --frozen-lockfile\n\
             bun install --frozen-lockfile --offline\n\
             bun install --frozen-lockfile\n\
             uv sync --locked --link-mode=clone --offline\n\
             uv sync --locked --link-mode=clone\n",
            compose.display(),
            compose.display(),
            override_path.display(),
            compose.display(),
            override_path.display(),
        );
        assert_eq!(recorded, expected);
        return;
    }

    let (sandbox, repo) = repo();
    let root = repo.parent().unwrap();
    let bin = root.join("bin");
    fs::create_dir(&bin).unwrap();
    let fixture = r#"#!/bin/sh
name=${0##*/}
printf '%s %s\n' "$name" "$*" >> "$WT_SYS_TEST_FIXTURE/commands"
case "$*" in
    *'config --services') printf 'app\n' ;;
    *--offline) exit 1 ;;
esac
"#;
    for name in ["docker", "pnpm", "bun", "uv"] {
        let path = bin.join(name);
        fs::write(&path, fixture).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let mut paths = vec![bin];
    paths.extend(std::env::split_paths(
        &std::env::var_os("PATH").unwrap_or_default(),
    ));
    let result = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "command_adapters_with_fixture_executables"])
        .env(fixture_var, root)
        .env("PATH", std::env::join_paths(paths).unwrap())
        .env("GIT_DIR", sandbox.path().join("wrong-dir"))
        .env("GIT_WORK_TREE", sandbox.path().join("wrong-tree"))
        .env("GIT_INDEX_FILE", sandbox.path().join("wrong-index"))
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stdout)
    );
}

#[cfg(unix)]
#[test]
fn node_abi_probe_failure_bypasses_cache_even_when_version_succeeds() {
    use std::os::unix::fs::PermissionsExt;

    let fixture_var = "WT_SYS_NODE_ABI_FAIL_FIXTURE";
    if let Some(root) = std::env::var_os(fixture_var) {
        let root = std::path::PathBuf::from(root);
        let cache = root.join("cache");
        for ws_name in ["ws1", "ws2"] {
            let ws = root.join(ws_name);
            fs::create_dir(&ws).unwrap();
            fs::write(ws.join("package-lock.json"), b"lock").unwrap();
            let outcome =
                provision_deps_with_outcome(&ws, DetectedPackageManager::Npm, &cache).unwrap();
            assert_eq!(outcome.state, DepsState::Installed);
            assert!(ws.join("node_modules/marker").is_file());
        }
        assert!(!cache.exists() || fs::read_dir(&cache).unwrap().next().is_none());
        return;
    }

    let tmp = tempfile::tempdir().unwrap();
    let bin = tmp.path().join("bin");
    fs::create_dir(&bin).unwrap();
    let fake_node = bin.join("node");
    fs::write(
        &fake_node,
        "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then echo v22.0.0; exit 0; fi\nexit 1\n",
    )
    .unwrap();
    fs::set_permissions(fake_node, fs::Permissions::from_mode(0o755)).unwrap();
    let fake_npm = bin.join("npm");
    fs::write(
        &fake_npm,
        "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then echo 10.9.0; exit 0; fi\nmkdir -p node_modules && printf ok > node_modules/marker\n",
    )
    .unwrap();
    fs::set_permissions(fake_npm, fs::Permissions::from_mode(0o755)).unwrap();

    let mut paths = vec![bin];
    paths.extend(std::env::split_paths(
        &std::env::var_os("PATH").unwrap_or_default(),
    ));
    let result = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "node_abi_probe_failure_bypasses_cache_even_when_version_succeeds",
        ])
        .env(fixture_var, tmp.path())
        .env("PATH", std::env::join_paths(paths).unwrap())
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&result.stdout),
        String::from_utf8_lossy(&result.stderr)
    );
}

#[test]
fn configured_subdirectory_contributes_to_recipe_and_digest() {
    let (_sandbox, root) = repo();
    let dir = root.join("frontend");
    fs::create_dir(&dir).unwrap();
    let config =
        WorktreeConfig::from_toml_str("[deps.npm]\nstrategy = 'skip'\ndir = 'frontend'").unwrap();
    fs::write(
        dir.join("package.json"),
        r#"{"scripts":{"test":"echo test"}}"#,
    )
    .unwrap();
    fs::write(dir.join("package-lock.json"), "").unwrap();
    assert_eq!(detect_package_manager(&root), DetectedPackageManager::None);
    let summary = detect_repo_recipe(&root, Some(&config)).unwrap();
    assert_eq!(summary.pkg_manager.as_deref(), Some("npm"));
    assert_eq!(
        summary.verify_cmd.as_deref(),
        Some("cd './frontend' && npm run test")
    );
    let mut previous = compute_workspace_provision_digest(&root, Some(&config)).unwrap();
    for name in ["package-lock.json", ".npmrc"] {
        fs::write(dir.join(name), "changed").unwrap();
        let digest = compute_workspace_provision_digest(&root, Some(&config)).unwrap();
        assert_ne!(digest, previous);
        previous = digest;
    }
    fs::write(root.join("pnpm-lock.yaml"), "").unwrap();
    assert_eq!(
        detect_repo_recipe(&root, Some(&config))
            .unwrap()
            .pkg_manager
            .as_deref(),
        Some("pnpm")
    );

    let outside = tempfile::tempdir().unwrap();
    fs::remove_dir_all(&dir).unwrap();
    std::os::unix::fs::symlink(outside.path(), dir).unwrap();
    assert_eq!(
        compute_workspace_provision_digest(&root, Some(&config))
            .unwrap_err()
            .to_structured()
            .code,
        wt_core::ErrorCode::PathEscape
    );
}

#[test]
fn sparse_worktree_fsmonitor_and_build_cache_env() {
    for bad in ["", ".", "../outside", "/tmp", "frontend/*"] {
        assert_eq!(
            validate_sparse_dirs(&[bad.into()])
                .unwrap_err()
                .to_structured()
                .code,
            wt_core::ErrorCode::PathEscape
        );
    }

    let (sandbox, repo_dir) = repo();
    fs::create_dir_all(repo_dir.join("frontend")).unwrap();
    fs::create_dir_all(repo_dir.join("backend")).unwrap();
    fs::write(repo_dir.join("frontend/index.ts"), "export {};\n").unwrap();
    fs::write(repo_dir.join("backend/main.go"), "package main\n").unwrap();
    git(&repo_dir, &["add", "."]);
    git(&repo_dir, &["commit", "-m", "add dirs"]);

    let sparse_wt = sandbox.path().join("sparse-wt");
    worktree_add_sparse(
        &repo_dir,
        &sparse_wt,
        "HEAD",
        Some("wt/sparse-1"),
        false,
        &["frontend".into()],
    )
    .unwrap();
    assert!(sparse_wt.join("frontend/index.ts").is_file());
    assert!(!sparse_wt.join("backend").exists());

    configure_worktree_git(&sparse_wt, true, &["frontend".into()]).unwrap();
    let fsmon = Command::new("git")
        .args([
            "-C",
            sparse_wt.to_str().unwrap(),
            "config",
            "--worktree",
            "--bool",
            "core.fsmonitor",
        ])
        .output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&fsmon.stdout).trim(), "true");

    let cache_root = sandbox.path().join("build-cache");
    let env = prepare_build_cache_env(
        "repo123",
        &wt_core::CacheConfig {
            turbo: true,
            sccache: true,
            go_build: true,
            ..Default::default()
        },
        Some(&cache_root),
    )
    .unwrap();
    assert!(Path::new(&env["TURBO_CACHE_DIR"]).is_dir());
    assert!(Path::new(&env["SCCACHE_DIR"]).is_dir());
    assert!(Path::new(&env["GOCACHE"]).is_dir());

    let existing = sandbox.path().join("existing-wt");
    worktree_add(&repo_dir, &existing, "HEAD", Some("wt/existing-1"), false).unwrap();
    fs::write(existing.join(".gitignore"), "*.env\n").unwrap();
    fs::write(existing.join("frontend/local.env"), "KEEP_IN_CONE=1\n").unwrap();
    fs::write(existing.join("backend/secret.env"), "KEEP_OUTSIDE=1\n").unwrap();
    let blocked = configure_worktree_git(&existing, false, &["frontend".into()]).unwrap_err();
    assert_eq!(
        blocked.to_structured().code,
        wt_core::ErrorCode::DirtyWorktree
    );
    assert!(existing.join("frontend/local.env").is_file());
    assert!(existing.join("backend/secret.env").is_file());

    fs::remove_file(existing.join("backend/secret.env")).unwrap();
    configure_worktree_git(&existing, false, &["frontend".into()]).unwrap();
    assert!(existing.join("frontend/local.env").is_file());
    assert!(!existing.join("backend").exists());

    let blocked_switch = configure_worktree_git(&existing, false, &["backend".into()]).unwrap_err();
    assert_eq!(
        blocked_switch.to_structured().code,
        wt_core::ErrorCode::DirtyWorktree
    );
    assert!(existing.join("frontend/local.env").is_file());
    fs::remove_file(existing.join("frontend/local.env")).unwrap();
    configure_worktree_git(&existing, false, &["backend".into()]).unwrap();
    assert!(existing.join("backend/main.go").is_file());
    assert!(!existing.join("frontend").exists());

    fs::create_dir_all(repo_dir.join("apps/frontend")).unwrap();
    fs::write(repo_dir.join("apps/frontend/page.ts"), "export {};\n").unwrap();
    git(&repo_dir, &["add", "apps"]);
    git(&repo_dir, &["commit", "-m", "add nested apps/frontend"]);
    let nested = sandbox.path().join("nested-wt");
    worktree_add(&repo_dir, &nested, "HEAD", Some("wt/nested-1"), false).unwrap();
    fs::write(nested.join(".gitignore"), "*.env\n").unwrap();
    fs::write(nested.join("apps/local.env"), "ANCESTOR=1\n").unwrap();
    configure_worktree_git(&nested, false, &["apps/frontend".into()]).unwrap();
    assert!(nested.join("apps/local.env").is_file());
    assert!(nested.join("apps/frontend/page.ts").is_file());
    assert!(!nested.join("backend").exists());
}
