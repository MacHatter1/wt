use std::{
    fs,
    io::{BufRead, BufReader, Write},
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Child, Command, Output, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

use serde_json::{Value, json};
use wt_core::{
    MAX_AGENTS_POINTER_TOKENS, MAX_INSPECT_TOKENS, MAX_OPEN_TOKENS, MAX_RUN_FAIL_TOKENS,
    MAX_RUN_PASS_TOKENS, assert_within_token_budget,
};

const WT: &str = env!("CARGO_BIN_EXE_wt");

struct Fixture {
    temp: tempfile::TempDir,
    repo: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let temp = tempfile::tempdir_in("/tmp").unwrap();
        let repo = temp.path().canonicalize().unwrap().join("repo");
        fs::create_dir(&repo).unwrap();
        checked(git(&repo, &["init", "-b", "main"]));
        checked(git(&repo, &["config", "user.name", "Workspace Test"]));
        checked(git(
            &repo,
            &["config", "user.email", "workspace@example.invalid"],
        ));
        checked(git(&repo, &["config", "core.hooksPath", ".git/hooks"]));
        fs::write(repo.join("README"), "fixture\n").unwrap();
        checked(git(&repo, &["add", "README"]));
        checked(git(&repo, &["commit", "-m", "Fixture"]));
        Self { temp, repo }
    }

    fn wt(&self, args: &[&str]) -> Output {
        capture(self.wt_command().args(args))
    }

    fn wt_command(&self) -> Command {
        let mut wt = command(&self.repo, WT);
        wt.env("HOME", self.temp.path())
            .env("XDG_CACHE_HOME", self.temp.path());
        wt
    }
}

fn command(path: &Path, program: &str) -> Command {
    let mut command = Command::new(program);
    command
        .current_dir(path)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env_remove("WT_IN_HOOK");
    for key in [
        "GIT_COMMON_DIR",
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
    ] {
        command.env_remove(key);
    }
    command
}

fn capture(command: &mut Command) -> Output {
    let mut child = command
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while child.try_wait().unwrap().is_none() {
        if Instant::now() >= deadline {
            child.kill().unwrap();
            let _ = child.wait();
            panic!("command timed out: {command:?}");
        }
        thread::sleep(Duration::from_millis(5));
    }
    child.wait_with_output().unwrap()
}

fn git(path: &Path, args: &[&str]) -> Output {
    capture(command(path, "git").args(args))
}

fn wt(path: &Path, args: &[&str]) -> Output {
    capture(command(path, WT).args(args))
}

fn checked(output: Output) -> String {
    assert!(output.status.success(), "{output:?}");
    String::from_utf8(output.stdout).unwrap()
}

fn value(payload: &str) -> Value {
    serde_json::from_str(payload).unwrap()
}

fn budget(label: &str, payload: &str, max: usize) {
    assert_within_token_budget(label, payload.trim_end(), max).unwrap();
}

#[test]
fn lifecycle_replays_runs_and_archives() {
    let fixture = Fixture::new();
    checked(fixture.wt(&["init", "--agents"]));
    checked(fixture.wt(&["init", "--agents"]));
    let pointer = fs::read_to_string(fixture.repo.join("AGENTS.md")).unwrap();
    assert_eq!(pointer.lines().count(), 1);
    budget("AGENTS.md", &pointer, MAX_AGENTS_POINTER_TOKENS);

    let open_args = ["open", "--request-id", "request-1", "--json"];
    let opened = checked(fixture.wt(&open_args));
    budget("open", &opened, MAX_OPEN_TOKENS);
    let state = value(&opened);
    assert_eq!(state["ready"], true);
    assert_eq!(state, value(&checked(fixture.wt(&open_args))));
    let path = Path::new(state["cwd"].as_str().unwrap());
    assert!(path.is_absolute());
    assert!(path.join(".env.wt").is_file());

    let inspected = checked(wt(path, &["inspect", "--json"]));
    budget("inspect", &inspected, MAX_INSPECT_TOKENS);
    assert_eq!(value(&inspected)["id"], state["id"]);
    assert_eq!(
        inspected,
        checked(fixture.wt(&["inspect", state["id"].as_str().unwrap(), "--json"]))
    );

    let pass = checked(wt(path, &["run", "--json", "--", "true"]));
    budget("run pass", &pass, MAX_RUN_PASS_TOKENS);
    assert_eq!(value(&pass)["ok"], true);

    let failing = [
        "run",
        "--json",
        "--",
        "sh",
        "-c",
        "echo 'error: broken'; exit 7",
    ];
    let fail = wt(path, &failing);
    assert_eq!(fail.status.code(), Some(7));
    let payload = String::from_utf8(fail.stdout).unwrap();
    budget("run fail", &payload, MAX_RUN_FAIL_TOKENS);
    let failed = value(&payload);
    assert_eq!(failed["repeat_count"], 0);
    let run_id = Path::new(failed["log"].as_str().unwrap())
        .file_stem()
        .unwrap()
        .to_str()
        .unwrap();
    let retry = wt(path, &failing);
    assert_eq!(retry.status.code(), Some(7));
    let repeated = value(&String::from_utf8(retry.stdout).unwrap());
    assert_eq!(repeated["fingerprint"], failed["fingerprint"]);
    assert_eq!(repeated["repeat_count"], 1);
    assert_eq!(repeated["same_as"], run_id);
    let page = value(&checked(wt(
        path,
        &["inspect", "--log", run_id, "--cursor", "0", "--json"],
    )));
    assert_eq!(page["lines"], json!(["error: broken"]));
    let end = value(&checked(wt(
        path,
        &["inspect", "--log", run_id, "--cursor", "1", "--json"],
    )));
    assert_eq!(end["lines"], json!([]));

    let missing = wt(path, &["finish", "--json"]);
    assert!(!missing.status.success());
    assert_eq!(
        value(&String::from_utf8(missing.stdout).unwrap())["error"]["code"],
        "E_INVALID_ARGS"
    );
    fs::write(path.join("unsaved"), "data").unwrap();
    let dirty = wt(path, &["finish", "--discard", "--json"]);
    assert!(!dirty.status.success());
    assert_eq!(
        value(&String::from_utf8(dirty.stdout).unwrap())["error"]["code"],
        "E_DIRTY_WORKTREE"
    );
    checked(git(path, &["add", "unsaved"]));
    checked(git(path, &["commit", "-m", "Unique"]));
    let head = checked(git(path, &["rev-parse", "HEAD"]));
    let unpushed = wt(path, &["finish", "--discard", "--json"]);
    assert!(!unpushed.status.success());
    assert_eq!(
        value(&String::from_utf8(unpushed.stdout).unwrap())["error"]["code"],
        "E_UNPUSHED_COMMITS"
    );
    let result = value(&checked(wt(
        path,
        &["finish", "--discard", "--force", "--json"],
    )));
    assert!(!path.exists());
    assert_eq!(
        checked(git(
            &fixture.repo,
            &["rev-parse", result["archive"].as_str().unwrap()]
        )),
        head
    );
}

#[test]
fn hook_chains_and_adopts_raw_worktree() {
    let fixture = Fixture::new();
    checked(git(&fixture.repo, &["config", "core.hooksPath", ".hooks"]));
    let hooks = fixture.repo.join(".hooks");
    fs::create_dir(&hooks).unwrap();
    let hook = hooks.join("post-checkout");
    fs::write(
        &hook,
        "#!/bin/sh\nprintf 'original hook output\\n'\nprintf 'original ran' > original-marker\n",
    )
    .unwrap();
    fs::set_permissions(hook, fs::Permissions::from_mode(0o755)).unwrap();
    checked(fixture.wt(&["init", "--hooks"]));
    checked(fixture.wt(&["init", "--hooks"]));
    let worktree = fixture.temp.path().join("native");
    let output = git(
        &fixture.repo,
        &["worktree", "add", "--detach", worktree.to_str().unwrap()],
    );
    assert!(output.status.success(), "{output:?}");
    assert!(
        [&output.stdout, &output.stderr]
            .into_iter()
            .any(|stream| { String::from_utf8_lossy(stream).contains("original hook output") }),
        "{output:?}"
    );
    assert_eq!(
        fs::read_to_string(worktree.join("original-marker")).unwrap(),
        "original ran"
    );
    let state = value(&fs::read_to_string(worktree.join(".wt/state.json")).unwrap());
    assert!(matches!(
        state["status"].as_str(),
        Some("ready" | "provisioning")
    ));
    checked(wt(&worktree, &["adopt", "--wait", "--timeout", "10"]));
}

#[test]
fn hook_blocks_untrusted_config_silently_even_with_zero_wait() {
    let fixture = Fixture::new();
    fs::write(fixture.repo.join(".worktree.toml"), "[ports]\nweb = 0\n").unwrap();
    checked(fixture.wt(&["init", "--hooks"]));
    let worktree = fixture.temp.path().join("blocked");
    checked(git(
        &fixture.repo,
        &["worktree", "add", "--detach", worktree.to_str().unwrap()],
    ));
    let state = value(&fs::read_to_string(worktree.join(".wt/state.json")).unwrap());
    assert_eq!(state["status"], "blocked-trust");
    let result = wt(
        &worktree,
        &["adopt", "--from-hook", "--wait", "--timeout", "0", "--json"],
    );
    assert!(result.stdout.is_empty());
    assert!(result.stderr.is_empty());
    assert!(result.status.success());
    let result = wt(&worktree, &["adopt", "--json"]);
    assert!(!result.status.success());
    assert_eq!(
        value(&String::from_utf8(result.stdout).unwrap())["error"]["code"],
        "E_UNTRUSTED_CONFIG"
    );
}

#[test]
fn claude_host_stdout_is_only_the_absolute_path() {
    let fixture = Fixture::new();
    checked(fixture.wt(&["init"]));
    let output = checked(fixture.wt(&["open", "--host", "claude-code", "--detached", "--json"]));
    assert_eq!(output.lines().count(), 1);
    let path = Path::new(output.trim_end_matches('\n'));
    assert!(path.is_absolute() && path.join(".git").is_file());
}

#[test]
fn mcp_stdio_lists_tools_and_ignores_notifications() {
    let fixture = Fixture::new();
    let input = fixture.temp.path().join("requests.jsonl");
    let mut file = fs::File::create(&input).unwrap();
    for request in [
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05"}}),
        json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
        json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}),
        json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"wt_finish","arguments":{}}}),
        json!({"jsonrpc":"2.0","id":4,"method":"ping"}),
        json!({"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"wt_unknown","arguments":{}}}),
    ] {
        writeln!(file, "{request}").unwrap();
    }
    let output = checked(capture(
        command(&fixture.repo, WT)
            .arg("mcp")
            .stdin(fs::File::open(input).unwrap()),
    ));
    let responses = output
        .lines()
        .map(value)
        .map(|reply| (reply["id"].as_u64().unwrap(), reply))
        .collect::<std::collections::BTreeMap<_, _>>();
    assert_eq!(responses.len(), 5);
    assert_eq!(responses[&1]["result"]["protocolVersion"], "2024-11-05");
    let tools = responses[&2]["result"]["tools"].as_array().unwrap();
    let names = tools
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(
        names,
        [
            "wt_open",
            "wt_adopt",
            "wt_list",
            "wt_run",
            "wt_inspect",
            "wt_finish"
        ]
    );
    assert_eq!(
        tools[0]["inputSchema"]["properties"]["sparse"],
        json!({"type": "array", "items": {"type": "string"}})
    );
    assert_eq!(responses[&4]["result"], json!({}));
    assert_eq!(responses[&5]["error"]["code"], -32602);
    let failure = &responses[&3]["result"];
    assert_eq!(failure["isError"], true);
    assert_eq!(
        value(failure["content"][0]["text"].as_str().unwrap())["error"]["code"],
        "E_INVALID_ARGS"
    );
}

#[test]
fn split_grants_and_zero_wait() {
    let fixture = Fixture::new();
    fs::write(fixture.repo.join(".env.local"), "FIXTURE=local\n").unwrap();
    fs::write(
        fixture.repo.join(".worktree.toml"),
        "[files]\nclone = ['.env*']\n[hooks]\nsetup = 'setup.sh'\n",
    )
    .unwrap();
    let script = fixture.repo.join("setup.sh");
    fs::write(&script, "#!/bin/sh\nsleep 1\ntouch .wt/setup-ran\n").unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    checked(git(&fixture.repo, &["add", "setup.sh"]));
    checked(git(&fixture.repo, &["commit", "-m", "Provide setup hook"]));
    checked(fixture.wt(&["trust", "--secrets"]));

    let worktree = fixture.temp.path().join("split");
    checked(git(
        &fixture.repo,
        &["worktree", "add", "--detach", worktree.to_str().unwrap()],
    ));
    let blocked = wt(&worktree, &["adopt", "--json"]);
    assert!(!blocked.status.success());
    let blocked = value(&String::from_utf8(blocked.stdout).unwrap());
    assert_eq!(blocked["error"]["code"], "E_UNTRUSTED_CONFIG");
    assert_eq!(blocked["error"]["keys"], json!(["exec"]));
    assert!(!worktree.join(".env.local").exists());

    checked(fixture.wt(&["trust", "--exec"]));
    let pending = value(&checked(wt(
        &worktree,
        &["adopt", "--wait", "--timeout", "0", "--json"],
    )));
    assert_eq!(pending["status"], "provisioning");
    assert!(worktree.join(".env.local").is_file());
    let store = wt_store::Store::open(&fixture.repo.join(".git/wt/state.sqlite3")).unwrap();
    let id = pending["id"].as_str().unwrap();
    let lease = store.get_worker_lease(id).unwrap().unwrap();
    assert_eq!(lease.pgid, i32::try_from(lease.pid).unwrap());
    assert!(lease.started_at_us > 0 && !lease.boot_id.is_empty() && lease.generation > 0);
    let ready = value(&checked(wt(
        &worktree,
        &["adopt", "--wait", "--timeout", "5", "--json"],
    )));
    assert_eq!(ready["status"], "ready");
    assert!(worktree.join(".wt/setup-ran").is_file());
    wait_until(|| store.get_worker_lease(id).unwrap().is_none());

    fs::write(
        fixture.repo.join(".git/info/exclude"),
        ".env.wt\n.wt/\n.env.local\n",
    )
    .unwrap();
    fs::write(worktree.join(".DS_Store"), "Finder metadata").unwrap();
    checked(wt(
        &worktree,
        &[
            "finish", "--land", "--branch", "landed", "--force", "--json",
        ],
    ));
    assert!(!worktree.exists());
    checked(git(
        &fixture.repo,
        &["rev-parse", "--verify", "refs/heads/landed"],
    ));
}

#[test]
fn gc_reports_then_reclaims_vanished_worktree_without_deleting_branch() {
    let fixture = Fixture::new();
    checked(fixture.wt(&["init"]));
    let opened = value(&checked(fixture.wt(&["open", "--json"])));
    let path = opened["cwd"].as_str().unwrap();
    let branch = opened["branch"].as_str().unwrap();
    fs::remove_dir_all(path).unwrap();
    let candidates = value(&checked(fixture.wt(&["gc", "--json"])));
    assert_eq!(candidates["stale"], json!([path]));
    assert_eq!(candidates["applied"], false);
    let reclaimed = value(&checked(fixture.wt(&["gc", "--apply", "--json"])));
    assert_eq!(reclaimed["stale"], json!([path]));
    let empty = value(&checked(fixture.wt(&["gc", "--json"])));
    assert_eq!(empty["stale"], json!([]));
    assert_eq!(empty["prunable"], json!([]));
    checked(git(
        &fixture.repo,
        &["rev-parse", "--verify", &format!("refs/heads/{branch}")],
    ));
}

#[test]
fn hook_releases_git_when_the_repo_lock_is_held() {
    let fixture = Fixture::new();
    checked(fixture.wt(&["init", "--hooks"]));
    let lock = wt_store::RepoLock::acquire(&fixture.repo.join(".git/wt/repo.lock")).unwrap();
    let worktree = fixture.temp.path().join("contended");
    checked(git(
        &fixture.repo,
        &["worktree", "add", "--detach", worktree.to_str().unwrap()],
    ));
    drop(lock);
    let adopted = value(&checked(wt(
        &worktree,
        &["adopt", "--wait", "--timeout", "5", "--json"],
    )));
    assert_eq!(adopted["status"], "ready");
}

#[test]
fn discard_passes_volume_deletion_to_compose_only_when_requested() {
    let fixture = Fixture::new();
    fs::write(
        fixture.repo.join(".worktree.toml"),
        "[compose]\nfile = 'compose.yml'\nproject = 'my-explicit-project'\n",
    )
    .unwrap();
    fs::write(fixture.repo.join("compose.yml"), "services: {}\n").unwrap();
    checked(git(&fixture.repo, &["add", "compose.yml"]));
    checked(git(&fixture.repo, &["commit", "-m", "Add Compose fixture"]));
    checked(fixture.wt(&["trust", "--exec"]));

    let bin = fixture.temp.path().join("bin");
    fs::create_dir(&bin).unwrap();
    let docker = bin.join("docker");
    fs::write(
        &docker,
        "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"$WT_TEST_DOCKER_LOG\"\n",
    )
    .unwrap();
    fs::set_permissions(docker, fs::Permissions::from_mode(0o755)).unwrap();
    let log = fixture.temp.path().join("docker.log");
    let mut paths = vec![bin];
    paths.extend(std::env::split_paths(&std::env::var_os("PATH").unwrap()));
    let path_var = std::env::join_paths(paths).unwrap();
    let call = |cwd: &Path, args: &[&str]| {
        checked(capture(
            command(cwd, WT)
                .args(args)
                .env("PATH", &path_var)
                .env("WT_TEST_DOCKER_LOG", &log),
        ))
    };

    for delete_volumes in [false, true] {
        let workspace = value(&call(&fixture.repo, &["open", "--json"]));
        assert_eq!(workspace["ready"], true);
        let mut args = vec!["finish", "--discard"];
        if delete_volumes {
            args.push("--delete-volumes");
        }
        call(Path::new(workspace["cwd"].as_str().unwrap()), &args);
    }
    let calls = fs::read_to_string(log).unwrap();
    let calls = calls.lines().collect::<Vec<_>>();
    assert_eq!(calls.len(), 4);
    assert!(calls[1].starts_with("compose -p my-explicit-project-"));
    assert!(calls[1].ends_with(" down"));
    assert!(calls[3].starts_with("compose -p my-explicit-project-"));
    assert!(calls[3].ends_with(" down -v"));
    assert_ne!(
        calls[1].split_whitespace().nth(2),
        calls[3].split_whitespace().nth(2)
    );
}

#[test]
fn trust_rejects_a_glob_matching_an_escaping_symlink() {
    let fixture = Fixture::new();
    let outside = fixture.temp.path().join("outside");
    fs::write(&outside, "outside repository").unwrap();
    std::os::unix::fs::symlink(outside, fixture.repo.join(".env.external")).unwrap();
    fs::write(
        fixture.repo.join(".worktree.toml"),
        "[files]\nclone = ['.env*']\n",
    )
    .unwrap();
    let denied = fixture.wt(&["trust", "--secrets", "--json"]);
    assert!(!denied.status.success());
    assert_eq!(
        value(&String::from_utf8(denied.stdout).unwrap())["error"]["code"],
        "E_PATH_ESCAPE"
    );
}

#[test]
fn fallback_trust_checks_linked_script_bytes() {
    let fixture = Fixture::new();
    let script = fixture.repo.join("setup.sh");
    fs::write(&script, "#!/bin/sh\ntouch .wt/approved\n").unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    checked(git(&fixture.repo, &["add", "setup.sh"]));
    checked(git(&fixture.repo, &["commit", "-m", "Add hook"]));
    fs::write(
        fixture.repo.join(".worktree.toml"),
        "[hooks]\nsetup = 'setup.sh'\nteardown = 'setup.sh'\n",
    )
    .unwrap();
    checked(fixture.wt(&["trust", "--exec"]));
    let path = fixture.temp.path().join("divergent");
    checked(git(
        &fixture.repo,
        &["worktree", "add", "--detach", path.to_str().unwrap()],
    ));
    fs::write(path.join("setup.sh"), "#!/bin/sh\ntouch .wt/unapproved\n").unwrap();
    let output = wt(&path, &["adopt", "--wait", "--json"]);
    assert!(!output.status.success());
    assert_eq!(
        value(&String::from_utf8(output.stdout).unwrap())["error"]["code"],
        "E_UNTRUSTED_CONFIG"
    );
    let finish = wt(&path, &["finish", "--discard", "--force", "--json"]);
    assert!(!finish.status.success());
    assert_eq!(
        value(&String::from_utf8(finish.stdout).unwrap())["error"]["code"],
        "E_UNTRUSTED_CONFIG"
    );
    assert!(!path.join(".wt/unapproved").exists());
}

#[test]
fn materialized_lockfile_requires_exec_and_manifest_changes_revoke_it() {
    let fixture = Fixture::new();
    fs::write(fixture.repo.join(".worktreeinclude"), "package-lock.json\n").unwrap();
    fs::write(fixture.repo.join("package-lock.json"), "{}\n").unwrap();
    fs::write(fixture.repo.join("package.json"), "{}\n").unwrap();
    checked(git(&fixture.repo, &["add", "package.json"]));
    checked(git(&fixture.repo, &["commit", "-m", "Add manifest"]));
    checked(fixture.wt(&["trust", "--secrets"]));
    let path = fixture.temp.path().join("install");
    checked(git(
        &fixture.repo,
        &["worktree", "add", "--detach", path.to_str().unwrap()],
    ));
    let blocked = value(&checked(wt(&path, &["adopt", "--wait", "--json"])));
    assert_eq!(blocked["status"], "blocked-trust");
    assert_eq!(blocked["error"]["keys"], json!(["exec"]));
    assert!(path.join("package-lock.json").is_file());

    let bin = fixture.temp.path().join("bin");
    fs::create_dir(&bin).unwrap();
    let npm = bin.join("npm");
    fs::write(
        &npm,
        "#!/bin/sh\ncase \"$1\" in --version) echo 10;; ci) touch .wt/installed;; esac\n",
    )
    .unwrap();
    fs::set_permissions(npm, fs::Permissions::from_mode(0o755)).unwrap();
    let node = bin.join("node");
    fs::write(&node, "#!/bin/sh\necho v20.0.0\n").unwrap();
    fs::set_permissions(&node, fs::Permissions::from_mode(0o755)).unwrap();
    let search_path = std::env::join_paths(
        std::iter::once(bin).chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();
    let adopt = || {
        capture(
            command(&path, WT)
                .env("PATH", &search_path)
                .args(["adopt", "--wait", "--json"]),
        )
    };
    assert!(!path.join(".wt/installed").exists());
    checked(wt(&path, &["trust", "--exec"]));
    let ready = value(&checked(adopt()));
    assert_eq!(ready["status"], "ready", "{ready}");
    fs::remove_file(path.join(".wt/installed")).unwrap();

    for (name, contents) in [
        ("package-lock.json", "{\"lockfileVersion\":3}"),
        ("package.json", "{\"name\":\"changed\"}"),
    ] {
        fs::write(path.join(name), contents).unwrap();
        let inspect = || {
            let start = Instant::now();
            let output = command(&path, WT)
                .env("PATH", &search_path)
                .args(["inspect", "--json"])
                .output()
                .unwrap();
            (start.elapsed(), value(&checked(output)))
        };
        let (mut elapsed, inspected) = inspect();
        assert_eq!(inspected["ready"], false);
        assert_eq!(inspected["status"], "degraded-deps");
        for _ in 0..4 {
            if elapsed < Duration::from_millis(15) {
                break;
            }
            elapsed = elapsed.min(inspect().0);
        }
        assert!(elapsed < Duration::from_millis(15), "{elapsed:?}");
        let run = wt(&path, &["run", "--json", "--", "touch", "ran"]);
        assert!(!run.status.success());
        assert_eq!(
            value(&String::from_utf8(run.stdout).unwrap())["error"]["msg"],
            "Provisioning inputs changed"
        );
        assert!(!path.join("ran").exists());
        assert!(!adopt().status.success());
        checked(wt(&path, &["trust", "--exec"]));
        assert_eq!(value(&checked(adopt()))["status"], "ready");
        assert!(path.join(".wt/installed").is_file());
        fs::remove_file(path.join(".wt/installed")).unwrap();
    }
    fs::write(node, "#!/bin/sh\necho v22.0.0\n").unwrap();
    assert_eq!(
        value(&checked(wt(&path, &["inspect", "--json"])))["ready"],
        true
    );
    let run = capture(
        command(&path, WT)
            .env("PATH", &search_path)
            .args(["run", "--json", "--", "touch", "ran"]),
    );
    assert!(!run.status.success());
    assert!(!path.join("ran").exists());
    let inspected = value(&checked(wt(&path, &["inspect", "--json"])));
    assert_eq!(inspected["status"], "degraded-deps");
    assert_eq!(value(&checked(adopt()))["status"], "ready");
    assert!(path.join(".wt/installed").is_file());
}

#[test]
fn adopted_unpushed_branch_survives_discard() {
    let fixture = Fixture::new();
    let path = fixture.temp.path().join("external");
    checked(git(
        &fixture.repo,
        &["worktree", "add", "-b", "external", path.to_str().unwrap()],
    ));
    checked(git(
        &path,
        &["commit", "--allow-empty", "-m", "External commit"],
    ));
    let head = checked(git(&path, &["rev-parse", "HEAD"]));
    checked(wt(&path, &["adopt", "--wait"]));
    let denied = wt(&path, &["finish", "--discard", "--json"]);
    assert!(!denied.status.success());
    assert_eq!(
        value(&String::from_utf8(denied.stdout).unwrap())["error"]["code"],
        "E_UNPUSHED_COMMITS"
    );
    assert!(path.is_dir());
    checked(wt(&path, &["finish", "--discard", "--force"]));
    assert_eq!(
        checked(git(&fixture.repo, &["rev-parse", "external"])),
        head
    );
}

#[test]
fn cloned_environment_secret_is_redacted_before_log_persistence() {
    let fixture = Fixture::new();
    fs::write(fixture.repo.join(".worktreeinclude"), ".env*\n").unwrap();
    let secret = "sensitive-fixture-value";
    fs::write(
        fixture.repo.join(".env.local"),
        format!("SECRET='{secret}'\n"),
    )
    .unwrap();
    checked(fixture.wt(&["trust", "--secrets"]));
    let path = fixture.temp.path().join("redaction");
    checked(git(
        &fixture.repo,
        &["worktree", "add", "--detach", path.to_str().unwrap()],
    ));
    checked(wt(&path, &["adopt", "--wait"]));
    let run = wt(
        &path,
        &[
            "run",
            "--json",
            "--",
            "sh",
            "-c",
            ". ./.env.local; printf 'error: %s\\n' \"$SECRET\"; exit 1",
        ],
    );
    assert_eq!(run.status.code(), Some(1));
    let payload = String::from_utf8(run.stdout).unwrap();
    let result = value(&payload);
    let log = fs::read_to_string(path.join(result["log"].as_str().unwrap())).unwrap();
    assert!(!log.contains(secret));
    assert!(!payload.contains(secret));
    assert!(log.contains("[REDACTED]"));
}

#[test]
fn oversized_json_is_bounded() {
    let fixture = Fixture::new();
    let path = fixture
        .temp
        .path()
        .join("a".repeat(240))
        .join("b".repeat(240))
        .join("c".repeat(240))
        .join("d".repeat(240));
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    checked(git(
        &fixture.repo,
        &["worktree", "add", "--detach", path.to_str().unwrap()],
    ));
    let adopted = checked(wt(&path, &["adopt", "--wait", "--json"]));
    budget("adopt", &adopted, MAX_OPEN_TOKENS);
    assert!(value(&adopted)["error"].is_object());
    let inspected = checked(wt(&path, &["inspect", "--json"]));
    budget("inspect", &inspected, MAX_INSPECT_TOKENS);
    assert!(value(&inspected)["last_error"].is_object());
    fs::write(
        path.join(".worktree.toml"),
        format!("{} !! invalid TOML", "e".repeat(4000)),
    )
    .unwrap();
    let failed = wt(&path, &["run", "--json", "--", "true"]);
    assert!(!failed.status.success());
    let failed = String::from_utf8(failed.stdout).unwrap();
    budget("run error", &failed, MAX_RUN_FAIL_TOKENS);
    assert!(value(&failed)["error"].is_object());
}

#[test]
fn cleanup_ignores_untrusted_service_records() {
    let fixture = Fixture::new();
    let witness = wt_exec::start_service(wt_exec::ServiceStartOptions {
        cwd: fixture.repo.clone(),
        name: "witness".into(),
        cmd: "exec sleep 30".into(),
        health: None,
        ready_timeout: Duration::from_secs(1),
        url: None,
    })
    .unwrap();
    struct Cleanup(wt_core::ServiceState);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = wt_exec::stop_owned_service(self.0.pid, self.0.pgid, Duration::ZERO);
        }
    }
    let witness = Cleanup(witness);
    for gc in [false, true] {
        let path = fixture.temp.path().join(format!("forged-{gc}"));
        checked(git(
            &fixture.repo,
            &["worktree", "add", "--detach", path.to_str().unwrap()],
        ));
        let adopted = value(&checked(wt(&path, &["adopt", "--wait", "--json"])));
        let state_path = path.join(".wt/state.json");
        let mut state = value(&fs::read_to_string(&state_path).unwrap());
        state["services"] = json!([witness.0]);
        fs::write(&state_path, state.to_string()).unwrap();
        let legacy = fixture
            .repo
            .join(".git/wt")
            .join(format!("{}.services.json", adopted["id"].as_str().unwrap()));
        fs::write(legacy, json!([witness.0.pgid]).to_string()).unwrap();
        assert!(value(&checked(wt(&path, &["inspect", "--json"])))["services"].is_null());
        if gc {
            let gitdir = checked(git(&path, &["rev-parse", "--absolute-git-dir"]));
            fs::remove_dir_all(gitdir.trim()).unwrap();
            checked(fixture.wt(&["gc", "--apply"]));
        } else {
            checked(wt(&path, &["finish", "--discard", "--force"]));
        }
        assert!(wt_exec::is_process_alive(witness.0.pid));
    }
}

#[test]
fn original_hook_environment_survives_wrapper_and_adoption() {
    let fixture = Fixture::new();
    let hook = fixture.repo.join(".git/hooks/post-checkout");
    fs::write(&hook, "#!/bin/sh\nprintf '%s|%s|%s' \"${GIT_DIR-unset}\" \"${GIT_INDEX_FILE-unset}\" \"${WT_IN_HOOK-unset}\" > hook-env\n").unwrap();
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
    let path = fixture.temp.path().join("hook-env");
    checked(git(
        &fixture.repo,
        &["worktree", "add", "--detach", path.to_str().unwrap()],
    ));
    checked(fixture.wt(&["init", "--hooks"]));
    checked(capture(
        command(&path, hook.to_str().unwrap())
            .env("GIT_DIR", "original-dir")
            .env("GIT_INDEX_FILE", "original-index")
            .args(["0000", "1111", "1"]),
    ));
    assert_eq!(
        fs::read_to_string(path.join("hook-env")).unwrap(),
        "original-dir|original-index|unset"
    );
    let wait_deadline = Instant::now() + Duration::from_secs(2);
    while !path.join(".wt/state.json").is_file() && Instant::now() < wait_deadline {
        thread::sleep(Duration::from_millis(10));
    }
    assert!(path.join(".wt/state.json").is_file());

    let _lock = wt_store::RepoLock::acquire(&fixture.repo.join(".git/wt/repo.lock")).unwrap();
    let wrapper = fs::read_to_string(&hook).unwrap();
    assert!(!wrapper.contains("git rev-parse"));
    let start = Instant::now();
    checked(capture(
        command(&path, hook.to_str().unwrap()).args(["0000", "1111", "1"]),
    ));
    assert!(
        start.elapsed() < Duration::from_millis(300),
        "{:?}",
        start.elapsed()
    );
}

#[test]
fn normal_commands_reconcile_vanished_worktrees() {
    let fixture = Fixture::new();
    let stale = value(&checked(fixture.wt(&["open", "--json"])));
    fs::remove_dir_all(stale["cwd"].as_str().unwrap()).unwrap();
    let store = wt_store::Store::open(&fixture.repo.join(".git/wt/state.sqlite3")).unwrap();
    let id = stale["id"].as_str().unwrap();
    assert!(store.get_workspace(id).unwrap().is_some());
    checked(fixture.wt(&["open", "--slug", "another", "--json"]));
    assert!(store.get_workspace(id).unwrap().is_none());
}

#[test]
fn stale_service_is_reported_unhealthy_and_restarted() {
    let fixture = Fixture::new();
    fs::write(
        fixture.repo.join(".worktree.toml"),
        "[services.test]\ncmd = 'exec sleep 30'\n",
    )
    .unwrap();
    checked(fixture.wt(&["trust", "--exec"]));
    let opened = value(&checked(fixture.wt(&["open", "--json"])));
    let path = Path::new(opened["cwd"].as_str().unwrap());
    let id = opened["id"].as_str().unwrap();
    let store = wt_store::Store::open(&fixture.repo.join(".git/wt/state.sqlite3")).unwrap();
    store
        .put_service(
            id,
            &wt_core::ServiceState {
                name: "test".into(),
                pid: u32::MAX,
                pgid: i32::MAX,
                url: None,
                healthy: true,
            },
        )
        .unwrap();
    assert_eq!(
        value(&checked(wt(path, &["inspect", "--json"])))["services"][0]["healthy"],
        false
    );
    let service = value(&checked(wt(path, &["run", "--service", "test", "--json"])));
    let stored = store.services(id).unwrap().pop().unwrap();
    assert_eq!(service["pid"], stored.pid);
    assert!(wt_exec::is_process_alive(stored.pid));
    checked(wt(path, &["finish", "--discard", "--force"]));
    assert!(store.services(id).unwrap().is_empty());
}

#[test]
fn workspace_member_and_lifecycle_changes_invalidate_exec_trust() {
    for (name, declaration, manifest) in [
        (
            "package.json",
            r#"{"workspaces":["packages/*"]}"#,
            "package.json",
        ),
        (
            "package.json",
            r#"{"workspaces":{"packages":["packages/*"]}}"#,
            "package.json",
        ),
        (
            "pnpm-workspace.yaml",
            "packages:\n  - 'packages/*'\n",
            "package.json",
        ),
        (
            "Cargo.toml",
            "[workspace]\nmembers = [\n  \"packages/*\",\n]\n",
            "Cargo.toml",
        ),
    ] {
        let fixture = Fixture::new();
        checked(fixture.wt(&["init"]));
        fs::write(fixture.repo.join(name), declaration).unwrap();
        let member = fixture.repo.join("packages/a");
        fs::create_dir_all(&member).unwrap();
        let member_contents = if manifest == "package.json" {
            r#"{"scripts":{"postinstall":"node './install task.js'"}}"#
        } else {
            "[package]\nname = \"a\"\nversion = \"0.1.0\"\n"
        };
        fs::write(member.join(manifest), member_contents).unwrap();
        fs::write(member.join("install task.js"), "// original\n").unwrap();
        if manifest == "package.json" {
            fs::write(fixture.repo.join("package-lock.json"), "{}").unwrap();
        } else {
            fs::write(fixture.repo.join("Cargo.lock"), "").unwrap();
        }
        for change in [manifest, "install task.js"] {
            if manifest == "Cargo.toml" && change.ends_with(".js") {
                continue;
            }
            checked(fixture.wt(&["trust", "--exec"]));
            let mut contents = fs::read_to_string(member.join(change)).unwrap();
            contents.push('\n');
            fs::write(member.join(change), contents).unwrap();
            let denied = fixture.wt(&["adopt", "--wait", "--json"]);
            assert!(!denied.status.success());
            assert_eq!(
                value(&String::from_utf8(denied.stdout).unwrap())["error"]["code"],
                "E_UNTRUSTED_CONFIG",
                "{name} {change}"
            );
        }
    }
}

#[test]
fn setup_and_teardown_redact_cloned_secret_in_raw_logs() {
    let fixture = Fixture::new();
    fs::write(
        fixture.repo.join(".worktree.toml"),
        "[files]\nclone = ['.env.local']\n[hooks]\nsetup = 'setup.sh'\nteardown = 'teardown.sh'\n",
    )
    .unwrap();
    let secret = "secret-used-by-both-hooks";
    fs::write(
        fixture.repo.join(".env.local"),
        format!("SECRET={secret}\n"),
    )
    .unwrap();
    for (name, exit) in [("setup.sh", 0), ("teardown.sh", 10)] {
        let script = fixture.repo.join(name);
        fs::write(
            &script,
            format!("#!/bin/sh\n. ./.env.local\nprintf '%s\\n' \"$SECRET\"\nexit {exit}\n"),
        )
        .unwrap();
        fs::set_permissions(script, fs::Permissions::from_mode(0o755)).unwrap();
    }
    checked(git(
        &fixture.repo,
        &["add", ".worktree.toml", "setup.sh", "teardown.sh"],
    ));
    checked(git(&fixture.repo, &["commit", "-m", "Add hooks"]));
    checked(fixture.wt(&["trust", "--exec", "--secrets"]));
    let workspace = value(&checked(fixture.wt(&["open", "--json"])));
    let path = Path::new(workspace["cwd"].as_str().unwrap());
    assert_eq!(workspace["status"], "ready");
    assert!(
        !wt(path, &["finish", "--discard", "--force"])
            .status
            .success()
    );
    for label in ["setup-", "teardown-"] {
        let log = fs::read_dir(path.join(".wt/logs"))
            .unwrap()
            .map(Result::unwrap)
            .find(|entry| entry.file_name().to_string_lossy().starts_with(label))
            .unwrap();
        let contents = fs::read_to_string(log.path()).unwrap();
        assert!(!contents.contains(secret));
        assert!(contents.contains("[REDACTED]"), "{contents}");
    }
}

#[test]
fn inspect_log_reports_a_truncated_final_line_and_bounds_json() {
    let fixture = Fixture::new();
    let workspace = value(&checked(fixture.wt(&["open", "--json"])));
    let path = Path::new(workspace["cwd"].as_str().unwrap());
    let log_dir = path.join(".wt/logs");
    fs::create_dir_all(&log_dir).unwrap();
    let inspect = || {
        let json = checked(wt(path, &["inspect", "--log", "test", "--json"]));
        budget("inspect log", &json, MAX_RUN_FAIL_TOKENS);
        value(&json)
    };
    for (line, truncated) in [
        ("".to_owned(), false),
        ("a".repeat(512), false),
        ("a".repeat(513), true),
        ("\0".repeat(900), true),
    ] {
        fs::write(log_dir.join("test.log"), &line).unwrap();
        let page = inspect();
        assert_eq!(page["truncated"], truncated);
        assert!(page["cursor"].is_null());
        if !line.is_empty() {
            assert!(!page["lines"][0].as_str().unwrap().is_empty());
        }
    }
    fs::write(
        log_dir.join("test.log"),
        format!("{}\n{}", "!".repeat(512), "!".repeat(512)),
    )
    .unwrap();
    let page = inspect();
    assert_eq!(page["truncated"], true);
    assert_eq!(page["cursor"], 1);
}

#[test]
fn hook_deadline_includes_slow_git_discovery() {
    let fixture = Fixture::new();
    let path = fixture.temp.path().join("slow-hook");
    checked(git(
        &fixture.repo,
        &["worktree", "add", "--detach", path.to_str().unwrap()],
    ));
    checked(fixture.wt(&["init", "--hooks"]));
    let bin = fixture.temp.path().join("bin");
    fs::create_dir(&bin).unwrap();
    let fake_git = bin.join("git");
    fs::write(
        &fake_git,
        "#!/bin/sh\nprintf '%s\n' \"$*\" >> \"$HOOK_TRACE\"\nexec /bin/sleep 1\n",
    )
    .unwrap();
    fs::set_permissions(fake_git, fs::Permissions::from_mode(0o755)).unwrap();
    let trace = fixture.temp.path().join("hook-trace");
    let search_path = std::env::join_paths(
        std::iter::once(bin).chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();
    let hook = fixture.repo.join(".git/hooks/post-checkout");
    let start = Instant::now();
    checked(capture(
        command(&path, hook.to_str().unwrap())
            .env("PATH", search_path)
            .env("HOOK_TRACE", &trace)
            .args(["0000", "1111", "1"]),
    ));
    let elapsed = start.elapsed();
    assert!(elapsed < Duration::from_millis(300), "{elapsed:?}");
    let invocations = fs::read_to_string(trace).unwrap();
    assert!(!invocations.contains("--git-dir"), "{invocations}");
    assert!(!invocations.contains("--git-common-dir"), "{invocations}");
    let lines: Vec<&str> = invocations.lines().collect();
    assert!((1..=2).contains(&lines.len()), "{invocations}");
    assert!(
        lines.iter().all(|line| line.contains("--show-toplevel")),
        "{invocations}"
    );
}

#[test]
fn workspace_globs_reject_escaping_members() {
    let fixture = Fixture::new();
    checked(fixture.wt(&["init"]));
    fs::write(
        fixture.repo.join("package.json"),
        r#"{"workspaces":["packages/*"]}"#,
    )
    .unwrap();
    let outside = fixture.temp.path().join("external-package");
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join("package.json"), "{}").unwrap();
    fs::create_dir(fixture.repo.join("packages")).unwrap();
    std::os::unix::fs::symlink(outside, fixture.repo.join("packages/escape")).unwrap();
    let denied = fixture.wt(&["trust", "--exec", "--json"]);
    assert!(!denied.status.success());
    assert_eq!(
        value(&String::from_utf8(denied.stdout).unwrap())["error"]["code"],
        "E_PATH_ESCAPE"
    );
}

#[test]
fn lifecycle_cd_script_change_invalidates_exec_trust() {
    let fixture = Fixture::new();
    fs::create_dir(fixture.repo.join("scripts")).unwrap();
    fs::write(
        fixture.repo.join("scripts/setup.js"),
        "console.log('v1');\n",
    )
    .unwrap();
    let hook = fixture.repo.join("setup.sh");
    fs::write(&hook, "#!/bin/sh\nexit 0\n").unwrap();
    fs::set_permissions(hook, fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(
        fixture.repo.join("package.json"),
        r#"{"name":"app","scripts":{"postinstall":"cd scripts && cd missing || node setup.js"}}"#,
    )
    .unwrap();
    fs::write(fixture.repo.join("package-lock.json"), "{}\n").unwrap();
    fs::write(
        fixture.repo.join(".worktree.toml"),
        "[deps.npm]\nstrategy = \"skip\"\n[hooks]\nsetup = \"setup.sh\"\n",
    )
    .unwrap();
    checked(git(&fixture.repo, &["add", "."]));
    checked(git(&fixture.repo, &["commit", "-m", "add cd lifecycle"]));
    checked(fixture.wt(&["trust", "--exec"]));

    let opened = value(&checked(fixture.wt(&["open", "--json"])));
    assert_eq!(opened["ready"], true);

    let ws = PathBuf::from(opened["cwd"].as_str().unwrap());
    fs::write(ws.join("scripts/setup.js"), "console.log('v2');\n").unwrap();
    let re_adopt = wt(&ws, &["adopt", "--json"]);
    assert!(!re_adopt.status.success());
    assert_eq!(
        value(&String::from_utf8(re_adopt.stdout).unwrap())["error"]["code"],
        "E_UNTRUSTED_CONFIG"
    );
}

#[test]
fn adding_wildcard_workspace_member_marks_inspect_stale() {
    let fixture = Fixture::new();
    fs::create_dir_all(fixture.repo.join("packages/a")).unwrap();
    fs::write(
        fixture.repo.join("package.json"),
        r#"{"name":"root","workspaces":["packages/*"]}"#,
    )
    .unwrap();
    fs::write(
        fixture.repo.join("packages/a/package.json"),
        r#"{"name":"a"}"#,
    )
    .unwrap();
    fs::write(fixture.repo.join("package-lock.json"), "{}\n").unwrap();
    checked(git(&fixture.repo, &["add", "."]));
    checked(git(&fixture.repo, &["commit", "-m", "add workspace"]));
    checked(fixture.wt(&["init"]));

    let opened = value(&checked(fixture.wt(&["open", "--json"])));
    let ws = PathBuf::from(opened["cwd"].as_str().unwrap());
    assert_eq!(
        value(&checked(wt(&ws, &["inspect", "--json"])))["ready"],
        true
    );

    fs::create_dir_all(ws.join("packages/b")).unwrap();
    fs::write(ws.join("packages/b/package.json"), r#"{"name":"b"}"#).unwrap();

    let inspected = value(&checked(wt(&ws, &["inspect", "--json"])));
    assert_eq!(inspected["ready"], false);
    assert_eq!(inspected["status"], "degraded-deps");
}

#[test]
fn tracked_hooks_stay_clean_and_forward_git_io() {
    let fixture = Fixture::new();
    let source = fixture.repo.join(".githooks");
    fs::create_dir(&source).unwrap();
    fs::write(fixture.repo.join(".worktree.toml"), "").unwrap();
    for (name, body) in [
        (
            "pre-commit",
            "printf '%s' \"$HOOK_TEST\" > commit-marker\nexit 19",
        ),
        (
            "pre-push",
            "printf '%s|%s|' \"$1\" \"$HOOK_TEST\"; cat\nexit 23",
        ),
        ("post-checkout", "printf '%s' \"$3\" > checkout-marker"),
    ] {
        let path = source.join(name);
        fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    }
    checked(git(&fixture.repo, &["add", "."]));
    checked(git(&fixture.repo, &["commit", "-m", "Track shared hooks"]));
    checked(git(
        &fixture.repo,
        &["config", "core.hooksPath", ".githooks"],
    ));
    let wrappers = fixture.repo.join(".git/wt/hooks");
    for _ in 0..2 {
        checked(fixture.wt(&["init", "--hooks"]));
        assert!(checked(git(&fixture.repo, &["status", "--porcelain"])).is_empty());
        assert_eq!(
            fs::read_to_string(wrappers.join(".wt-original-hooks-path")).unwrap(),
            ".githooks"
        );
    }
    let commit = capture(
        command(&fixture.repo, wrappers.join("pre-commit").to_str().unwrap())
            .env("HOOK_TEST", "inherited"),
    );
    assert_eq!(commit.status.code(), Some(19));
    assert_eq!(
        fs::read_to_string(fixture.repo.join("commit-marker")).unwrap(),
        "inherited"
    );
    let mut push = command(&fixture.repo, wrappers.join("pre-push").to_str().unwrap())
        .env("HOOK_TEST", "inherited")
        .arg("remote with spaces")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    push.stdin
        .take()
        .unwrap()
        .write_all(b"refs/heads/main abc refs/heads/main def\n")
        .unwrap();
    let push = push.wait_with_output().unwrap();
    assert_eq!(push.status.code(), Some(23));
    assert_eq!(
        push.stdout,
        b"remote with spaces|inherited|refs/heads/main abc refs/heads/main def\n"
    );

    let linked = fixture.temp.path().join("hooks-linked");
    checked(git(
        &fixture.repo,
        &["worktree", "add", "--detach", linked.to_str().unwrap()],
    ));
    assert_eq!(
        fs::read_to_string(linked.join("checkout-marker")).unwrap(),
        "1"
    );
    assert!(linked.join(".wt/state.json").is_file());
    let linked_hook = linked.join(".githooks/pre-push");
    fs::write(&linked_hook, "#!/bin/sh\nexit 24\n").unwrap();
    let local = capture(&mut command(
        &linked,
        wrappers.join("pre-push").to_str().unwrap(),
    ));
    assert_eq!(local.status.code(), Some(24));
    fs::remove_file(linked_hook).unwrap();
    let fallback =
        capture(command(&linked, wrappers.join("pre-push").to_str().unwrap()).stdin(Stdio::null()));
    assert_eq!(fallback.status.code(), Some(23));
}

#[test]
fn subdirectory_npm_inputs_control_provisioning_and_trust() {
    let fixture = Fixture::new();
    let front = fixture.repo.join("frontend");
    fs::create_dir(&front).unwrap();
    fs::write(
        front.join("package.json"),
        r#"{"scripts":{"postinstall":"sh setup.sh"},"workspaces":["packages/*"]}"#,
    )
    .unwrap();
    fs::write(front.join("setup.sh"), "echo first").unwrap();
    fs::write(front.join("package-lock.json"), "{}").unwrap();
    checked(fixture.wt(&["init"]));
    let config = fixture.repo.join(".worktree.toml");
    let generated = fs::read_to_string(&config).unwrap();
    assert!(generated.contains("[deps.npm]\nstrategy = \"skip\"\ndir = \"frontend\""));
    fs::write(
        &config,
        generated.replace(
            "[deps.npm]\nstrategy = \"skip\"",
            "[deps.npm]\nstrategy = \"auto\"",
        ),
    )
    .unwrap();
    checked(git(&fixture.repo, &["add", "."]));
    checked(git(&fixture.repo, &["commit", "-m", "Configure frontend"]));
    checked(fixture.wt(&["trust", "--exec"]));

    let bin = fixture.temp.path().join("bin");
    fs::create_dir(&bin).unwrap();
    for (name, script) in [
        (
            "npm",
            "#!/bin/sh\ncase \"$1\" in --version) echo 10;; ci) test -f package-lock.json && mkdir -p node_modules && cp setup.sh node_modules/module;; esac\n",
        ),
        ("node", "#!/bin/sh\necho v20.0.0:115\n"),
    ] {
        let path = bin.join(name);
        fs::write(&path, script).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let search_path = std::env::join_paths(
        std::iter::once(bin).chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();
    let adopt = |path: &Path| {
        capture(
            command(path, WT)
                .env("PATH", &search_path)
                .env("HOME", fixture.temp.path())
                .env("XDG_CACHE_HOME", fixture.temp.path())
                .args(["adopt", "--wait", "--json"]),
        )
    };
    let mut warm = PathBuf::new();
    for (label, expected) in [("cold", "installed"), ("warm", "cloned")] {
        let linked = fixture.temp.path().join(label);
        checked(git(
            &fixture.repo,
            &["worktree", "add", "--detach", linked.to_str().unwrap()],
        ));
        let ready = value(&checked(adopt(&linked)));
        assert_eq!(ready["status"], "ready", "{ready}");
        assert_eq!(ready["deps"], expected, "{ready}");
        assert_eq!(
            fs::read_to_string(linked.join("frontend/node_modules/module")).unwrap(),
            "echo first"
        );
        assert!(!linked.join("node_modules").exists());
        #[cfg(target_os = "macos")]
        checked(capture(command(&linked, "/usr/bin/xattr").args([
            "-p",
            "com.apple.metadata:com_apple_backup_excludeItem",
            "frontend/node_modules",
        ])));
        warm = linked;
    }

    for (input, contents) in [
        ("package-lock.json", "{\"lockfileVersion\":3}"),
        ("setup.sh", "echo new script"),
        (".npmrc", "ignore-scripts=true"),
        ("packages/member/package.json", "{}"),
    ] {
        let file = warm.join("frontend").join(input);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, contents).unwrap();
        let inspected = value(&checked(wt(&warm, &["inspect", "--json"])));
        assert_eq!(inspected["status"], "degraded-deps", "{input}: {inspected}");
        let blocked = adopt(&warm);
        assert!(!blocked.status.success(), "{input}: {blocked:?}");
        assert!(
            String::from_utf8_lossy(&blocked.stdout).contains("E_UNTRUSTED_CONFIG"),
            "{blocked:?}"
        );
        checked(wt(&warm, &["trust", "--exec"]));
        assert_eq!(value(&checked(adopt(&warm)))["status"], "ready");
    }

    let valid = fs::read_to_string(&config).unwrap();
    for dir in ["../outside", "/tmp", "", "."] {
        fs::write(
            &config,
            valid.replace("\"frontend\"", &format!("\"{dir}\"")),
        )
        .unwrap();
        let output = fixture.wt(&["trust", "--exec", "--json"]);
        assert!(!output.status.success());
        assert!(
            String::from_utf8_lossy(&output.stdout).contains("E_PATH_ESCAPE"),
            "{output:?}"
        );
    }
    fs::write(config, valid).unwrap();
    let outside = fixture.temp.path().join("outside");
    fs::rename(&front, &outside).unwrap();
    std::os::unix::fs::symlink(outside, &front).unwrap();
    let output = fixture.wt(&["trust", "--exec", "--json"]);
    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("E_PATH_ESCAPE"),
        "{output:?}"
    );
}

#[test]
fn subdir_parent_lifecycle_script_and_late_added_git_hook_are_enforced() {
    let fixture = Fixture::new();
    fs::create_dir_all(fixture.repo.join("frontend")).unwrap();
    fs::create_dir_all(fixture.repo.join("scripts")).unwrap();
    fs::write(
        fixture.repo.join("scripts/setup.js"),
        "console.log('v1');\n",
    )
    .unwrap();
    fs::write(
        fixture.repo.join("frontend/package.json"),
        r#"{"name":"fe","scripts":{"postinstall":"node ../scripts/setup.js"}}"#,
    )
    .unwrap();
    fs::write(fixture.repo.join("frontend/package-lock.json"), "{}\n").unwrap();
    fs::write(
        fixture.repo.join(".worktree.toml"),
        "[deps.npm]\ndir = \"frontend\"\nstrategy = \"auto\"\n",
    )
    .unwrap();

    let hooks_dir = fixture.repo.join(".githooks");
    fs::create_dir(&hooks_dir).unwrap();
    checked(git(
        &fixture.repo,
        &["config", "--local", "core.hooksPath", ".githooks"],
    ));
    checked(git(&fixture.repo, &["add", "."]));
    checked(git(&fixture.repo, &["commit", "-m", "initial monorepo"]));
    checked(fixture.wt(&["init", "--hooks"]));
    checked(fixture.wt(&["trust", "--exec"]));

    let ws = fixture.temp.path().join("linked-monorepo");
    checked(git(
        &fixture.repo,
        &["worktree", "add", "--detach", ws.to_str().unwrap()],
    ));
    let _ = wt(&ws, &["adopt", "--wait"]);
    fs::write(ws.join("scripts/setup.js"), "console.log('v2');\n").unwrap();
    let blocked = wt(&ws, &["adopt", "--json"]);
    assert!(!blocked.status.success(), "{blocked:?}");
    assert_eq!(
        value(&String::from_utf8(blocked.stdout).unwrap())["error"]["code"],
        "E_UNTRUSTED_CONFIG"
    );

    let commit_msg = hooks_dir.join("commit-msg");
    fs::write(
        &commit_msg,
        "#!/bin/sh\necho blocked-by-new-hook >&2\nexit 42\n",
    )
    .unwrap();
    fs::set_permissions(&commit_msg, fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(fixture.repo.join("README"), "trigger commit-msg\n").unwrap();
    checked(git(&fixture.repo, &["add", "README"]));
    let commit = git(&fixture.repo, &["commit", "-m", "test late hook"]);
    assert!(!commit.status.success(), "{commit:?}");
    assert!(
        String::from_utf8_lossy(&commit.stderr).contains("blocked-by-new-hook"),
        "{commit:?}"
    );
    let stale_push = fixture.repo.join(".git/wt/hooks/push-to-checkout");
    assert!(!stale_push.exists());
    let main_push = fixture.repo.join(".githooks/push-to-checkout");
    fs::write(
        &stale_push,
        format!(
            "#!/bin/sh\nhook='./.githooks/push-to-checkout'\nif [ ! -f \"$hook\" ] || [ ! -x \"$hook\" ]; then\n    hook='{}'\nfi\nif [ -f \"$hook\" ] && [ -x \"$hook\" ]; then\n    exec \"$hook\" \"$@\"\nfi\n",
            main_push.display()
        ),
    )
    .unwrap();
    let lookalike = fixture.repo.join(".git/wt/hooks/custom-user-hook");
    let lookalike_body =
        "#!/bin/sh\nhook=/usr/bin/true\n# custom user script\nexec \"$hook\" \"$@\"\n";
    fs::write(&lookalike, lookalike_body).unwrap();
    checked(fixture.wt(&["init", "--hooks"]));
    assert!(!stale_push.exists());
    assert_eq!(fs::read_to_string(&lookalike).unwrap(), lookalike_body);
}

#[test]
fn open_with_sparse_fsmonitor_and_build_cache_env() {
    let fixture = Fixture::new();
    fs::create_dir_all(fixture.repo.join("frontend")).unwrap();
    fs::create_dir_all(fixture.repo.join("backend")).unwrap();
    fs::write(
        fixture.repo.join("frontend/app.ts"),
        "export const x = 1;\n",
    )
    .unwrap();
    fs::write(fixture.repo.join("backend/server.go"), "package main\n").unwrap();
    fs::write(
        fixture.repo.join(".worktree.toml"),
        "[git]\nfsmonitor = true\nsparse = ['backend']\n\n[deps.backend]\nmanager = 'npm'\ndir = 'backend'\nstrategy = 'skip'\n\n[cache]\nturbo = true\ngo_build = true\n",
    )
    .unwrap();
    checked(git(&fixture.repo, &["add", "."]));
    checked(git(
        &fixture.repo,
        &["commit", "-m", "add sparse + cache config"],
    ));
    checked(fixture.wt(&["trust", "--exec"]));

    let opened = value(&checked(
        fixture.wt(&["open", "--sparse", "frontend", "--json"]),
    ));
    let ws = PathBuf::from(opened["cwd"].as_str().unwrap());
    assert_eq!(opened["ready"], true);
    assert!(ws.join("frontend/app.ts").is_file());
    assert!(!ws.join("backend").exists());
    let store = wt_store::Store::open(&fixture.repo.join(".git/wt/state.sqlite3")).unwrap();
    assert_eq!(
        store
            .get_workspace_sparse(opened["id"].as_str().unwrap())
            .unwrap(),
        Some(vec!["frontend".to_owned()]),
    );
    checked(wt(&ws, &["adopt", "--wait", "--force"]));
    assert_eq!(
        checked(git(&ws, &["sparse-checkout", "list"])).trim(),
        "frontend"
    );
    assert!(!ws.join("backend").exists());

    let env_wt = fs::read_to_string(ws.join(".env.wt")).unwrap();
    assert!(env_wt.contains("TURBO_CACHE_DIR="), "{env_wt}");
    assert!(env_wt.contains("GOCACHE="), "{env_wt}");

    let fsmon = checked(git(
        &ws,
        &["config", "--worktree", "--bool", "core.fsmonitor"],
    ));
    assert_eq!(fsmon.trim(), "true");

    let bad = fixture.wt(&["open", "--sparse", "../outside", "--json"]);
    assert!(!bad.status.success());
    assert_eq!(
        value(&String::from_utf8(bad.stdout).unwrap())["error"]["code"],
        "E_PATH_ESCAPE"
    );
}

fn error_payload(output: Output, code: &str) -> Value {
    assert!(!output.status.success(), "{output:?}");
    let error = value(&String::from_utf8(output.stdout).unwrap())["error"].clone();
    assert_eq!(error["code"], code, "{error}");
    error
}

fn opened_workspace(fixture: &Fixture) -> (String, PathBuf) {
    let opened = value(&checked(fixture.wt(&["open", "--json"])));
    assert_eq!(opened["status"], "ready", "{opened}");
    (
        opened["id"].as_str().unwrap().to_owned(),
        PathBuf::from(opened["cwd"].as_str().unwrap()),
    )
}

#[test]
fn finish_protects_ignored_files_in_both_modes() {
    let fixture = Fixture::new();
    fs::write(
        fixture.repo.join(".gitignore"),
        ".env.local\nnode_modules/\n*.private\n",
    )
    .unwrap();
    checked(git(&fixture.repo, &["add", ".gitignore"]));
    checked(git(
        &fixture.repo,
        &["commit", "-m", "Ignore fixture files"],
    ));
    for mode in ["--land", "--discard"] {
        let (_, path) = opened_workspace(&fixture);
        fs::create_dir_all(path.join("apps/web/node_modules")).unwrap();
        fs::write(path.join("apps/web/node_modules/cache"), "disposable").unwrap();
        fs::create_dir_all(path.join("src/target")).unwrap();
        fs::write(path.join("src/target/.env.local"), "nested secret").unwrap();
        fs::write(path.join(".env.local"), "edited locally").unwrap();
        fs::write(path.join("apps/web/dev.private"), "private notes").unwrap();
        let denied = error_payload(wt(&path, &["finish", mode, "--json"]), "E_DIRTY_WORKTREE");
        assert!(denied["msg"].as_str().unwrap().contains("--force"));
        let keys = denied["keys"].as_array().unwrap();
        assert_eq!(keys.len(), 3, "{keys:?}");
        assert!(
            keys.contains(&json!(".env.local"))
                && keys.contains(&json!("apps/web/dev.private"))
                && keys.contains(&json!("src/target/.env.local"))
        );
        assert_eq!(
            fs::read_to_string(path.join(".env.local")).unwrap(),
            "edited locally"
        );
        checked(wt(&path, &["finish", mode, "--force"]));
        assert!(!path.exists());
    }
    let (_, path) = opened_workspace(&fixture);
    fs::create_dir_all(path.join("node_modules")).unwrap();
    fs::write(path.join("node_modules/cache"), "disposable").unwrap();
    checked(wt(&path, &["finish", "--discard"]));
}

#[test]
fn finish_protects_dirty_submodules_even_with_git_ignore_setting() {
    let fixture = Fixture::new();
    let submodule = Fixture::new();
    checked(git(
        &fixture.repo,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            submodule.repo.to_str().unwrap(),
            "vendor",
        ],
    ));
    checked(git(
        &fixture.repo,
        &[
            "config",
            "-f",
            ".gitmodules",
            "submodule.vendor.ignore",
            "all",
        ],
    ));
    checked(git(&fixture.repo, &["add", ".gitmodules"]));
    checked(git(&fixture.repo, &["commit", "-m", "Add submodule"]));
    let (_, path) = opened_workspace(&fixture);
    checked(git(
        &path,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "update",
            "--init",
        ],
    ));
    fs::write(path.join("vendor/README"), "local submodule changes").unwrap();
    let denied = error_payload(
        wt(&path, &["finish", "--discard", "--json"]),
        "E_DIRTY_WORKTREE",
    );
    assert!(denied["msg"].as_str().unwrap().contains("dirty submodules"));
    assert_eq!(
        fs::read_to_string(path.join("vendor/README")).unwrap(),
        "local submodule changes"
    );
    checked(git(&path.join("vendor"), &["restore", "README"]));
    let submodule_git_dir = checked(git(
        &path.join("vendor"),
        &["rev-parse", "--absolute-git-dir"],
    ));
    let info = Path::new(submodule_git_dir.trim()).join("info");
    fs::create_dir_all(&info).unwrap();
    fs::write(info.join("exclude"), "local-notes\n").unwrap();
    fs::write(path.join("vendor/local-notes"), "ignored submodule notes").unwrap();
    let denied = error_payload(
        wt(&path, &["finish", "--discard", "--json"]),
        "E_DIRTY_WORKTREE",
    );
    assert_eq!(denied["keys"], json!(["vendor/local-notes"]));
    checked(wt(&path, &["finish", "--discard", "--force"]));
    assert!(!path.exists());
}

#[test]
fn inspect_rejects_symlink_logs_and_invalid_ids() {
    let fixture = Fixture::new();
    let (_, path) = opened_workspace(&fixture);
    fs::write(path.join(".env"), "FIXTURE=local fixture data\n").unwrap();
    fs::create_dir_all(path.join(".wt/logs")).unwrap();
    std::os::unix::fs::symlink("../../.env", path.join(".wt/logs/service-demo.log")).unwrap();
    error_payload(
        wt(&path, &["inspect", "--log", "service-demo", "--json"]),
        "E_PATH_ESCAPE",
    );
    for invalid in ["../demo", "demo/child", "foo..bar", "demo\\child", ""] {
        error_payload(
            wt(&path, &["inspect", "--log", invalid, "--json"]),
            "E_INVALID_ARGS",
        );
    }
}

#[test]
fn list_joins_managed_and_unmanaged_worktrees() {
    let fixture = Fixture::new();
    fs::write(fixture.repo.join(".worktree.toml"), "[ports]\nweb = 0\n").unwrap();
    checked(fixture.wt(&["trust", "--exec"]));
    let (id, path) = opened_workspace(&fixture);
    checked(git(
        &fixture.repo,
        &["worktree", "lock", path.to_str().unwrap()],
    ));
    let rows = value(&checked(fixture.wt(&["list", "--json"])));
    let rows = rows.as_array().unwrap();
    assert_eq!(rows.len(), 2);
    let main = rows.iter().find(|row| row["branch"] == "main").unwrap();
    assert!(main["id"].is_null() && main["status"].is_null() && main["deps"].is_null());
    assert_eq!(main["locked"], false);
    let managed = rows.iter().find(|row| row["id"] == id).unwrap();
    assert_eq!(managed["path"], json!(path));
    assert_eq!(managed["status"], "ready");
    assert_eq!(managed["deps"], "skipped");
    assert!(managed["ports"]["web"].as_u64().unwrap() > 0);
    assert_eq!(managed["services"], json!([]));
    assert_eq!(managed["locked"], true);
    let human = checked(fixture.wt(&["ls"]));
    assert!(human.contains("unmanaged") && human.contains("ready") && human.contains("[locked]"));
}

#[test]
fn untrust_revokes_only_requested_checkout_scopes() {
    let fixture = Fixture::new();
    fs::write(
        fixture.repo.join(".worktree.toml"),
        "[files]\nclone = ['.env.local']\n[services.example]\ncmd = 'true'\n",
    )
    .unwrap();
    checked(fixture.wt(&["trust", "--all"]));
    let (id, path) = opened_workspace(&fixture);
    checked(wt(&path, &["trust", "--all"]));
    assert_eq!(
        value(&checked(wt(&path, &["untrust", "--all", "--json"])))["revoked"],
        2
    );
    assert_eq!(
        value(&checked(fixture.wt(&["untrust", "--secrets", "--json"])))["revoked"],
        1
    );
    let blocked = error_payload(wt(&path, &["adopt", &id, "--json"]), "E_UNTRUSTED_CONFIG");
    assert_eq!(blocked["keys"], json!(["secrets"]));
    assert_eq!(
        value(&checked(fixture.wt(&["untrust", "--exec", "--json"])))["revoked"],
        1
    );
    assert_eq!(
        value(&checked(fixture.wt(&["untrust", "--all", "--json"])))["revoked"],
        0
    );
}

#[test]
fn deinit_restores_direct_hooks_and_agents_after_reinstall() {
    let fixture = Fixture::new();
    let hook = fixture.repo.join(".git/hooks/post-checkout");
    let original = "#!/bin/sh\nexit 0\n";
    fs::write(&hook, original).unwrap();
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
    let agents = fixture.repo.join("AGENTS.md");
    fs::write(&agents, "Existing instructions without a final newline").unwrap();
    checked(fixture.wt(&["init", "--hooks", "--agents"]));
    let script = fs::read_to_string(&hook).unwrap();
    fs::write(&hook, format!("{script}# stale generated script\n")).unwrap();
    checked(fixture.wt(&["init", "--hooks", "--agents"]));
    assert_eq!(fs::read_to_string(&hook).unwrap(), script);
    assert_eq!(
        fs::read_to_string(hook.with_extension("wt-original")).unwrap(),
        original
    );
    let output = value(&checked(fixture.wt(&["deinit", "--json"])));
    assert_eq!(output, json!({"hooks": true, "agents": true}));
    assert_eq!(
        checked(git(
            &fixture.repo,
            &["config", "--local", "--get", "core.hooksPath"]
        ))
        .trim(),
        ".git/hooks"
    );
    assert_eq!(fs::read_to_string(&hook).unwrap(), original);
    assert_eq!(
        fs::metadata(hook).unwrap().permissions().mode() & 0o777,
        0o755
    );
    assert_eq!(
        fs::read_to_string(agents).unwrap(),
        "Existing instructions without a final newline"
    );
    assert_eq!(
        value(&checked(fixture.wt(&["deinit", "--all", "--json"]))),
        json!({"hooks": false, "agents": false})
    );
}

#[test]
fn deinit_removes_wrapper_and_restores_inherited_hooks_path() {
    let fixture = Fixture::new();
    checked(git(
        &fixture.repo,
        &["config", "--local", "--unset", "core.hooksPath"],
    ));
    let hooks = fixture.repo.join("hooks");
    fs::create_dir(&hooks).unwrap();
    let original = hooks.join("post-checkout");
    fs::write(&original, "#!/bin/sh\nexit 3\n").unwrap();
    fs::set_permissions(&original, fs::Permissions::from_mode(0o755)).unwrap();
    let global = fixture.temp.path().join("gitconfig");
    fs::write(&global, "[core]\n    hooksPath = hooks\n").unwrap();
    let wt = |args: &[&str]| {
        checked(capture(
            fixture
                .wt_command()
                .args(args)
                .env("GIT_CONFIG_GLOBAL", &global),
        ))
    };
    wt(&["init", "--hooks", "--agents"]);
    let wrapper = fixture.repo.join(".git/wt/hooks");
    assert!(wrapper.join("post-checkout").is_file());
    wt(&["deinit", "--hooks"]);
    assert!(!wrapper.exists());
    assert!(fixture.repo.join("AGENTS.md").exists());
    assert!(
        !git(
            &fixture.repo,
            &["config", "--local", "--get", "core.hooksPath"]
        )
        .status
        .success()
    );
    assert_eq!(fs::read_to_string(original).unwrap(), "#!/bin/sh\nexit 3\n");
    wt(&["deinit", "--agents"]);
    assert!(!fixture.repo.join("AGENTS.md").exists());
}

#[test]
fn force_adopt_reprovisions_named_dependency_targets() {
    let fixture = Fixture::new();
    for dir in ["apps/one", "apps/two"] {
        fs::create_dir_all(fixture.repo.join(dir)).unwrap();
        fs::write(fixture.repo.join(dir).join("package.json"), "{}").unwrap();
    }
    fs::write(
        fixture.repo.join(".worktree.toml"),
        r#"
[deps.one]
manager = 'npm'
dir = 'apps/one'
run = 'mkdir -p node_modules && touch node_modules/one'
[deps.two]
manager = 'npm'
dir = 'apps/two'
run = 'mkdir -p node_modules && touch node_modules/two'
[deps.skipped]
manager = 'npm'
dir = 'missing'
strategy = 'skip'
run = 'exit 42'
"#,
    )
    .unwrap();
    checked(git(&fixture.repo, &["add", "."]));
    checked(git(&fixture.repo, &["commit", "-m", "Add named targets"]));
    checked(fixture.wt(&["trust", "--exec"]));
    let (_, path) = opened_workspace(&fixture);
    let first = path.join("apps/one/node_modules/one");
    let second = path.join("apps/two/node_modules/two");
    assert!(first.is_file() && second.is_file());
    assert!(!path.join("apps/one/node_modules/two").exists());
    fs::remove_file(&first).unwrap();
    fs::remove_file(&second).unwrap();
    checked(wt(&path, &["adopt", "--wait"]));
    assert!(!first.exists() && !second.exists());
    let adopted = value(&checked(wt(
        &path,
        &["adopt", "--force", "--wait", "--json"],
    )));
    assert_eq!(adopted["status"], "ready", "{adopted}");
    assert!(first.is_file() && second.is_file());
}

#[test]
fn run_uses_the_invoking_subdirectory_with_workspace_env_and_logs() {
    let fixture = Fixture::new();
    fs::create_dir_all(fixture.repo.join("apps/web space")).unwrap();
    fs::write(fixture.repo.join("apps/web space/marker"), "relative").unwrap();
    checked(git(&fixture.repo, &["add", "."]));
    checked(git(
        &fixture.repo,
        &["commit", "-m", "Add subdirectory fixture"],
    ));
    let (_, path) = opened_workspace(&fixture);
    let (_, other) = opened_workspace(&fixture);
    fs::write(path.join(".env.wt"), "WT_FIXTURE=from_root\n").unwrap();
    let dir = path.join("apps/web space");
    for workspace in [None, Some(path.as_path())] {
        let mut args = vec!["run", "--json"];
        if let Some(workspace) = workspace {
            args.push(workspace.to_str().unwrap());
        }
        args.extend([
            "--",
            "/bin/sh",
            "-c",
            "test -f marker && test \"$WT_FIXTURE\" = from_root",
        ]);
        let output = value(&checked(wt(&dir, &args)));
        assert_eq!(output["ok"], true);
        assert!(path.join(output["log"].as_str().unwrap()).is_file());
        assert!(!dir.join(".wt").exists());
    }
    checked(wt(
        &dir,
        &["run", other.to_str().unwrap(), "--", "test", "-f", "README"],
    ));
}

struct RunningChild(Child);

impl Drop for RunningChild {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn wait_until(mut ready: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !ready() {
        assert!(Instant::now() < deadline, "fixture deadline expired");
        thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn mcp_adopts_lists_and_serves_requests_during_run() {
    let fixture = Fixture::new();
    let (_, path) = opened_workspace(&fixture);
    let raw = fixture.temp.path().join("raw");
    checked(git(
        &fixture.repo,
        &["worktree", "add", "--detach", raw.to_str().unwrap()],
    ));
    let mut child = RunningChild(
        fixture
            .wt_command()
            .arg("mcp")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut stdin = child.0.stdin.take().unwrap();
    let stdout = child.0.stdout.take().unwrap();
    let (tx, rx) = mpsc::channel();
    let reader = thread::spawn(move || {
        for line in BufReader::new(stdout).lines() {
            if tx.send(value(&line.unwrap())).is_err() {
                break;
            }
        }
    });
    let mut send = |id, method, params: Value| {
        writeln!(
            stdin,
            "{}",
            json!({"jsonrpc":"2.0","id":id,"method":method,"params":params})
        )
        .unwrap();
        stdin.flush().unwrap();
    };
    let call = |name, arguments: Value| json!({"name": name, "arguments": arguments});
    let receive = || rx.recv_timeout(Duration::from_secs(5)).unwrap();
    let payload = |reply: &Value| value(reply["result"]["content"][0]["text"].as_str().unwrap());

    send(
        1,
        "tools/call",
        call("wt_adopt", json!({"path":raw,"wait":true,"timeout":4})),
    );
    let adopted = receive();
    assert_eq!(adopted["id"], 1);
    assert_eq!(adopted["result"]["isError"], false, "{adopted}");
    assert_eq!(payload(&adopted)["status"], "ready");

    send(
        2,
        "tools/call",
        call(
            "wt_run",
            json!({
                "workspace":path,
                "cmd":["/bin/sh", "-c",
                    "touch .wt/run-started; for t in 1 2 3 4 5 6 7 8 9 10 11 12; do test ! -e .wt/run-release || exit 0; sleep 1; done; exit 1"]
            }),
        ),
    );
    wait_until(|| path.join(".wt/run-started").is_file());
    send(
        3,
        "tools/call",
        call("wt_inspect", json!({"workspace":path})),
    );
    send(4, "tools/call", call("wt_list", json!({})));
    send(5, "ping", json!({}));
    let mut remaining = std::collections::BTreeSet::from([3, 4, 5]);
    for _ in 0..3 {
        let reply = receive();
        let id = reply["id"].as_u64().unwrap();
        assert!(
            remaining.remove(&id),
            "unexpected response during run: {reply}"
        );
        match id {
            3 => assert_eq!(payload(&reply)["status"], "ready"),
            4 => assert!(
                payload(&reply)
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|entry| entry["path"] == payload(&adopted)["cwd"]
                        && entry["id"] == payload(&adopted)["id"])
            ),
            5 => assert_eq!(reply["result"], json!({})),
            _ => unreachable!(),
        }
    }
    fs::write(path.join(".wt/run-release"), "").unwrap();
    let ran = receive();
    assert_eq!(ran["id"], 2);
    assert_eq!(payload(&ran)["ok"], true);
    drop(stdin);
    wait_until(|| child.0.try_wait().unwrap().is_some());
    assert!(child.0.wait().unwrap().success());
    reader.join().unwrap();
}

#[test]
fn mcp_marks_degraded_provisioning_as_tool_error() {
    let fixture = Fixture::new();
    fs::write(
        fixture.repo.join(".worktree.toml"),
        "[hooks]\nsetup = 'setup.sh'\n",
    )
    .unwrap();
    fs::write(fixture.repo.join("setup.sh"), "#!/bin/sh\nexit 1\n").unwrap();
    fs::set_permissions(
        fixture.repo.join("setup.sh"),
        fs::Permissions::from_mode(0o755),
    )
    .unwrap();
    checked(git(&fixture.repo, &["add", "."]));
    checked(git(
        &fixture.repo,
        &["commit", "-m", "Add failing setup hook"],
    ));
    checked(fixture.wt(&["trust", "--exec"]));
    let raw = fixture.temp.path().join("raw");
    checked(git(
        &fixture.repo,
        &["worktree", "add", "--detach", raw.to_str().unwrap()],
    ));
    let input = fixture.temp.path().join("mcp-input");
    let mut file = fs::File::create(&input).unwrap();
    for request in [
        json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"wt_open"}}),
        json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"wt_adopt","arguments":{"path":raw,"wait":true}}}),
    ] {
        writeln!(file, "{request}").unwrap();
    }
    let output = checked(capture(
        fixture
            .wt_command()
            .arg("mcp")
            .stdin(fs::File::open(input).unwrap()),
    ));
    assert_eq!(output.lines().count(), 2);
    for reply in output.lines().map(value) {
        assert_eq!(reply["result"]["isError"], true, "{reply}");
        let payload = value(reply["result"]["content"][0]["text"].as_str().unwrap());
        assert_eq!(payload["status"], "degraded-deps");
    }
}

#[test]
fn inspect_and_run_recover_abandoned_provisioning_and_adopt_retries_it() {
    let fixture = Fixture::new();
    let store = wt_store::Store::open(&fixture.repo.join(".git/wt/state.sqlite3")).unwrap();
    for recovery in ["inspect", "run", "adopt"] {
        let (id, path) = opened_workspace(&fixture);
        let mut record = store.get_workspace(&id).unwrap().unwrap();
        record.status = wt_core::ProvisionStatus::Provisioning;
        record.deps = wt_core::DepsState::Provisioning;
        store.upsert_workspace(&record).unwrap();
        let mut state = wt_store::read_state_file(&path).unwrap().unwrap();
        state.status = record.status;
        state.deps = record.deps;
        wt_store::write_state_file(&path, &state).unwrap();
        let lease = wt_core::WorkerLease {
            workspace_id: id.clone(),
            generation: 1,
            pid: u32::MAX,
            pgid: i32::MAX,
            started_at_us: 1,
            boot_id: wt_exec::current_boot_id(),
        };
        store.set_worker_lease(&lease).unwrap();
        let lock = wt_exec::ProvisionLock::try_acquire(&path).unwrap().unwrap();
        let pending = value(&checked(wt(&path, &["inspect", "--json"])));
        assert_eq!(pending["status"], "provisioning");
        assert_eq!(store.get_worker_lease(&id).unwrap(), Some(lease));
        drop(lock);
        match recovery {
            "inspect" => {
                let failed = value(&checked(wt(&path, &["inspect", "--json"])));
                assert_eq!(failed["status"], "failed");
                assert!(
                    failed["last_error"]["fix"]
                        .as_str()
                        .unwrap()
                        .contains("wt adopt --wait")
                );
            }
            "run" => {
                let failed = error_payload(
                    wt(
                        &path,
                        &["run", "--wait-timeout", "0", "--json", "--", "true"],
                    ),
                    "E_PROVISION_TIMEOUT",
                );
                assert!(failed["fix"].as_str().unwrap().contains("wt adopt --wait"));
            }
            "adopt" => {
                let recovered = value(&checked(wt(&path, &["adopt", "--wait", "--json"])));
                assert_eq!(recovered["status"], "ready");
            }
            _ => unreachable!(),
        }
        let status = if recovery == "adopt" {
            wt_core::ProvisionStatus::Ready
        } else {
            wt_core::ProvisionStatus::Failed
        };
        assert_eq!(store.get_workspace(&id).unwrap().unwrap().status, status);
        assert!(store.get_worker_lease(&id).unwrap().is_none());
    }
}

#[test]
fn service_persists_failed_health_and_redacts_cloned_secrets() {
    let fixture = Fixture::new();
    fs::write(
        fixture.repo.join(".worktree.toml"),
        r#"
[files]
clone = ['.env.local']
[services.test]
cmd = '. ./.env.local; printf "%s\n" "$SERVICE_KEY"; exec sleep 20'
health = 'false'
ready_timeout_secs = 0
"#,
    )
    .unwrap();
    let secret = "a-cloned-service-secret";
    fs::write(
        fixture.repo.join(".env.local"),
        format!("SERVICE_KEY={secret}\n"),
    )
    .unwrap();
    checked(fixture.wt(&["trust", "--all"]));
    let (id, path) = opened_workspace(&fixture);
    let service = value(&checked(wt(&path, &["run", "--service", "test", "--json"])));
    let store = wt_store::Store::open(&fixture.repo.join(".git/wt/state.sqlite3")).unwrap();
    let ownership = store.list_service_ownership(&id).unwrap().pop().unwrap();
    assert_eq!(service["pid"], ownership.pid);
    assert_eq!(service["healthy"], false);
    assert!(!ownership.healthy);
    let identity = wt_core::ProcessIdentity {
        pid: ownership.pid,
        pgid: ownership.pgid,
        boot_id: ownership.boot_id.unwrap(),
        started_at_us: ownership.started_at_us.unwrap(),
    };
    assert!(wt_exec::verify_process_identity(&identity));
    let inspected = value(&checked(wt(&path, &["inspect", "--json"])));
    assert_eq!(inspected["services"][0]["healthy"], false);
    let reused = value(&checked(wt(&path, &["run", "--service", "test", "--json"])));
    assert_eq!(reused["pid"], identity.pid);
    assert_eq!(reused["healthy"], false);
    let log = path.join(".wt/logs/service-test.log");
    wait_until(|| fs::read_to_string(&log).is_ok_and(|contents| !contents.is_empty()));
    let raw = fs::read_to_string(log).unwrap();
    assert!(!raw.contains(secret) && raw.contains("[REDACTED]"), "{raw}");
    let inspected = value(&checked(wt(
        &path,
        &["inspect", "--log", "service-test", "--json"],
    )));
    assert_eq!(inspected["lines"], json!(["[REDACTED]"]));
    checked(wt(&path, &["finish", "--discard", "--force"]));
    wait_until(|| !wt_exec::verify_process_identity(&identity));
}

#[test]
fn gc_prunes_cache_without_reclaiming_locked_worktree_runtime() {
    let fixture = Fixture::new();
    fs::write(
        fixture.repo.join(".worktree.toml"),
        "[cache]\nmax_bytes = 0\nmax_age_days = 30\n[ports]\nweb = 0\n",
    )
    .unwrap();
    checked(fixture.wt(&["trust", "--exec"]));
    let (id, path) = opened_workspace(&fixture);
    checked(git(
        &fixture.repo,
        &["worktree", "lock", path.to_str().unwrap()],
    ));
    fs::remove_dir_all(&path).unwrap();
    let cache_base = if cfg!(target_os = "macos") {
        fixture.temp.path().join("Library/Caches")
    } else {
        fixture.temp.path().to_path_buf()
    };
    let entry = cache_base.join("wt/deps/cached-dependencies");
    fs::create_dir_all(&entry).unwrap();
    fs::write(entry.join("fixture"), b"four").unwrap();
    let report = value(&checked(fixture.wt(&["gc", "--json"])));
    assert_eq!(report["stale"], json!([]));
    assert_eq!(report["prunable"], json!([]));
    assert_eq!(report["cache_pruned"]["removed_entries"], 0);
    assert!(entry.is_dir());

    opened_workspace(&fixture);
    let store = wt_store::Store::open(&fixture.repo.join(".git/wt/state.sqlite3")).unwrap();
    assert!(store.get_workspace(&id).unwrap().is_some());
    let applied = value(&checked(fixture.wt(&["gc", "--apply", "--json"])));
    assert_eq!(
        applied["cache_pruned"],
        json!({"removed_entries":1,"removed_staging":0,"reclaimed_bytes":4})
    );
    assert!(!entry.exists());
    assert!(store.get_workspace(&id).unwrap().is_some());
    assert!(
        wt_store::get_ports(&store, &id)
            .unwrap()
            .contains_key("web")
    );
    assert!(
        wt_sys::worktree_list_porcelain(&fixture.repo)
            .unwrap()
            .iter()
            .any(|entry| entry.path == path && entry.locked)
    );
}

#[test]
fn finish_releases_the_repository_lock_during_teardown() {
    let fixture = Fixture::new();
    fs::write(
        fixture.repo.join(".worktree.toml"),
        "[hooks]\nteardown = 'teardown.sh'\n",
    )
    .unwrap();
    let script = fixture.repo.join("teardown.sh");
    fs::write(&script, "#!/bin/sh\ntouch .wt/teardown-started\nfor i in 1 2 3 4 5 6 7 8 9 10; do\n  if test -f .wt/teardown-release; then exit 0; fi\n  sleep 1\ndone\nexit 1\n").unwrap();
    fs::set_permissions(script, fs::Permissions::from_mode(0o755)).unwrap();
    checked(git(&fixture.repo, &["add", "."]));
    checked(git(
        &fixture.repo,
        &["commit", "-m", "Add gated teardown hook"],
    ));
    checked(fixture.wt(&["trust", "--exec"]));
    let (_, path) = opened_workspace(&fixture);
    let mut finish = RunningChild(
        command(&path, WT)
            .args(["finish", "--discard"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    wait_until(|| path.join(".wt/teardown-started").is_file());
    let lock = wt_store::RepoLock::try_acquire(&fixture.repo.join(".git/wt/repo.lock")).unwrap();
    assert!(lock.is_some());
    drop(lock);
    fs::write(path.join(".wt/teardown-release"), "").unwrap();
    wait_until(|| finish.0.try_wait().unwrap().is_some());
    assert!(finish.0.wait().unwrap().success());
}

#[test]
fn service_cleanup_and_restart_check_stored_process_identity() {
    let fixture = Fixture::new();
    fs::write(
        fixture.repo.join(".worktree.toml"),
        "[services.test]\ncmd = 'exec sleep 15'\n",
    )
    .unwrap();
    checked(fixture.wt(&["trust", "--exec"]));
    let (_, witness) = wt_exec::start_service_with_redactions(
        wt_exec::ServiceStartOptions {
            cwd: fixture.repo.clone(),
            name: "witness".into(),
            cmd: "exec sleep 30".into(),
            health: None,
            ready_timeout: Duration::ZERO,
            url: None,
        },
        &[],
    )
    .unwrap();
    struct Stop(wt_core::ProcessIdentity);
    impl Drop for Stop {
        fn drop(&mut self) {
            let _ = wt_exec::stop_verified_service(&self.0);
        }
    }
    let witness = Stop(witness);
    let store = wt_store::Store::open(&fixture.repo.join(".git/wt/state.sqlite3")).unwrap();
    for mode in ["restart", "finish", "gc", "lazy"] {
        let (id, path) = opened_workspace(&fixture);
        store
            .record_service_ownership(
                &id,
                &wt_core::ServiceOwnership {
                    name: "test".into(),
                    pid: witness.0.pid,
                    pgid: witness.0.pgid,
                    started_at_us: Some(witness.0.started_at_us + 1),
                    boot_id: Some(witness.0.boot_id.clone()),
                    url: None,
                    healthy: true,
                },
            )
            .unwrap();
        match mode {
            "restart" => {
                let service = value(&checked(wt(&path, &["run", "--service", "test", "--json"])));
                assert_ne!(service["pid"], witness.0.pid);
                checked(wt(&path, &["finish", "--discard"]));
            }
            "finish" => {
                checked(wt(&path, &["finish", "--discard"]));
            }
            "gc" | "lazy" => {
                fs::remove_dir_all(&path).unwrap();
                if mode == "gc" {
                    checked(fixture.wt(&["gc", "--apply"]));
                } else {
                    opened_workspace(&fixture);
                }
            }
            _ => unreachable!(),
        }
        assert!(store.list_service_ownership(&id).unwrap().is_empty());
        assert!(
            wt_exec::verify_process_identity(&witness.0),
            "{mode} signaled an unrelated process"
        );
    }
}

#[test]
fn cli_identifies_this_wt_and_hides_the_hook_flag() {
    let fixture = Fixture::new();
    assert_eq!(
        checked(fixture.wt(&["--version"])).trim(),
        concat!("wt ", env!("CARGO_PKG_VERSION"), " (MacHatter1/wt)")
    );
    assert!(!checked(fixture.wt(&["adopt", "--help"])).contains("--from-hook"));
}

#[test]
fn disk_reports_clone_sharing_across_worktrees() {
    const SIZE: u64 = 2 * 1024 * 1024;
    let fixture = Fixture::new();
    let linked = fixture.temp.path().canonicalize().unwrap().join("linked");
    let nested = fixture.repo.join("nested");
    for (branch, path) in [("feature", &linked), ("inner", &nested)] {
        checked(git(
            &fixture.repo,
            &["worktree", "add", "-b", branch, path.to_str().unwrap()],
        ));
    }
    // A registered worktree whose directory is gone must not break the report.
    let gone = fixture.temp.path().join("gone");
    checked(git(
        &fixture.repo,
        &["worktree", "add", "--detach", gone.to_str().unwrap()],
    ));
    fs::remove_dir_all(&gone).unwrap();
    let cache = fixture.temp.path().join("Library/Caches/wt/deps");
    fs::create_dir_all(&cache).unwrap();

    let source = cache.join("blob");
    fs::write(&source, vec![7; SIZE as usize]).unwrap();
    for root in [&fixture.repo, &linked] {
        checked(capture(
            Command::new("/bin/cp")
                .arg("-c")
                .arg(&source)
                .arg(root.join("blob")),
        ));
    }
    fs::write(linked.join("own"), vec![9; SIZE as usize]).unwrap();

    let report = value(&checked(fixture.wt(&["disk", "--json"])));
    assert_eq!(report["exact_physical"], true);
    let entries = report["entries"].as_array().unwrap();
    let labels = entries
        .iter()
        .map(|entry| entry["label"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(labels, ["main", "feature", "inner", "dependency cache"]);
    assert_eq!(entries[1]["path"], json!(linked));
    let bytes = |index: usize, field: &str| entries[index][field].as_u64().unwrap();
    for index in [0, 1, 3] {
        assert!(bytes(index, "shared_bytes") >= SIZE, "{report}");
    }
    assert!(bytes(0, "reclaimable_bytes") < SIZE);
    assert!((SIZE..2 * SIZE).contains(&bytes(1, "reclaimable_bytes")));
    assert!(bytes(1, "apparent_bytes") >= 2 * SIZE);
    assert!(bytes(2, "apparent_bytes") < SIZE);
    assert_eq!(bytes(3, "apparent_bytes"), SIZE);
    assert_eq!(bytes(3, "reclaimable_bytes"), 0);
    assert_eq!(bytes(3, "file_count"), 1);
    let totals = &report["totals"];
    let total = |field: &str| totals[field].as_u64().unwrap();
    assert_eq!(
        total("apparent_bytes"),
        (0..entries.len())
            .map(|index| bytes(index, "apparent_bytes"))
            .sum::<u64>()
    );
    assert_eq!(total("cow_saved_bytes"), 2 * SIZE);
    assert_eq!(
        total("physical_bytes"),
        total("apparent_bytes") - total("cow_saved_bytes")
    );

    // Any worktree of the repository gives the same view.
    let human = checked(capture(
        command(&linked, WT)
            .arg("disk")
            .env("HOME", fixture.temp.path()),
    ));
    let lines = human.lines().collect::<Vec<_>>();
    assert_eq!(
        lines[0]
            .split("  ")
            .map(str::trim)
            .filter(|cell| !cell.is_empty())
            .collect::<Vec<_>>(),
        ["WORKSPACE", "APPARENT (du)", "RECLAIMABLE", "SHARED"]
    );
    assert!(lines[4].starts_with("dependency cache"), "{human}");
    assert!(lines[4].ends_with("2.0 MiB"), "{human}");
    assert!(
        lines[1..5].iter().all(|line| line.len() == lines[0].len()),
        "{human}"
    );
    for label in [
        "Total apparent:",
        "Actual physical on disk:",
        "Saved by APFS CoW:",
    ] {
        assert!(lines.iter().any(|line| line.starts_with(label)), "{human}");
    }
    assert!(lines.last().unwrap().ends_with("4.0 MiB"), "{human}");
    assert!(!human.contains("estimates"), "{human}");
}

#[test]
fn disk_outside_a_repository_reports_a_structured_error() {
    let temp = tempfile::tempdir_in("/tmp").unwrap();
    let output = wt(temp.path(), &["disk", "--json"]);
    assert!(!output.status.success());
    assert_eq!(
        value(&String::from_utf8(output.stdout).unwrap())["error"]["code"],
        "E_NOT_A_REPO"
    );
}
