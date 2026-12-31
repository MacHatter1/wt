#![cfg(unix)]

use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use wt_core::{ErrorCode, MAX_RUN_FAIL_TOKENS, MAX_RUN_PASS_TOKENS, assert_within_token_budget};
use wt_exec::{
    ProvisionLock, ReducerKind, RunOptions, ServiceStartOptions, compute_fingerprint,
    detect_reducer, is_process_alive, load_env_file, process_pgid, read_log_page, reduce_output,
    run_in_workspace, run_in_workspace_with_redactions, spawn_detached_worker, start_service,
    stop_owned_service, stop_process_group, strip_ansi_and_progress,
};

#[test]
fn command_output_budgets() {
    let fixtures = [
        (
            "pnpm exec vitest run",
            ReducerKind::VitestJest,
            " RUN  v3.2.0\n ✓ src/smoke.test.ts (23 tests) 18ms\n Tests  23 passed (23)\n",
            " FAIL  src/api.test.ts > client > parses response\nAssertionError: expected 404 to be 200\n",
        ),
        (
            "uv run pytest -q",
            ReducerKind::Pytest,
            "collected 42 items\n tests/test_web.py ........ [100%]\n===== 42 passed in 1.4s =====\n",
            "________________ test_load ________________\nE       AssertionError: assert None == 'ready'\nFAILED tests/test_web.py::test_load\n",
        ),
        (
            "cargo test --workspace",
            ReducerKind::Cargo,
            "   Compiling wt v0.1.0\n    Finished test [unoptimized] target(s) in 1.4s\ntest result: ok. 7 passed; 0 failed; 0 ignored\n",
            "test handles_empty ... FAILED\nthread 'handles_empty' panicked at src/lib.rs:41:5:\nerror: test failed, to rerun pass -p wt\n",
        ),
        (
            "npx tsc --noEmit",
            ReducerKind::Tsc,
            "Files: 40\nLines of TypeScript: 1792\nCheck time: 1.4s\n",
            "src/index.ts(12,7): error TS2322: Type 'string' is not assignable to type 'number'.\n",
        ),
        (
            "./node_modules/.bin/eslint .",
            ReducerKind::Eslint,
            "eslint:cli-engine File linting complete in: 123ms\n",
            "src/index.js\n  22:14  error  'value' is assigned a value but never used  no-unused-vars\n✖ 1 problem (1 error, 0 warnings)\n",
        ),
    ];
    for (cmd, kind, pass, fail) in fixtures {
        assert_eq!(detect_reducer(cmd), kind);
        let noise = "\x1b[2Ktransforming (10)\rtransforming (200)\r\n".repeat(80);
        let diagnostic = fail
            .lines()
            .find(|line| {
                line.contains("FAIL") || line.contains("error") || line.contains("AssertionError")
            })
            .unwrap();
        let pass_raw = format!("{noise}{pass}");
        let fail_raw = format!("{noise}{fail}{}", format!("{diagnostic}\n").repeat(80));
        let log = PathBuf::from(".wt/logs/run-123.log");
        let good = reduce_output(cmd, 0, &pass_raw, 123, log.clone());
        let bad = reduce_output(cmd, 1, &fail_raw, 123, log);
        for (output, budget) in [
            (good, MAX_RUN_PASS_TOKENS),
            (bad.clone(), MAX_RUN_FAIL_TOKENS),
        ] {
            assert_within_token_budget(cmd, &serde_json::to_string(&output).unwrap(), budget)
                .unwrap();
        }
        assert!(
            bad.errors
                .iter()
                .any(|line| line.contains(diagnostic.trim()))
        );
        assert!(bad.truncated);
        assert!(bad.cursor.unwrap() >= 80);
    }
}

#[test]
fn pass_keeps_summary_at_exact_budget() {
    let run = |suffix: &str| {
        reduce_output(
            "vitest",
            0,
            &format!("Tests: {suffix}"),
            0,
            ".wt/logs/out.log".into(),
        )
    };
    let base = serde_json::to_string(&run("x")).unwrap().chars().count();
    let exact = "x".repeat(MAX_RUN_PASS_TOKENS * 35 / 10 - base + 1);
    let output = run(&exact);
    let json = serde_json::to_string(&output).unwrap();
    assert_eq!(wt_core::estimate_tokens(&json), MAX_RUN_PASS_TOKENS);
    assert_eq!(
        output.summary.as_deref(),
        Some(format!("Tests: {exact}").as_str())
    );
    assert_eq!(run(&(exact + "x")).summary.as_deref(), Some("Passed"));
}

#[test]
fn fingerprints_ignore_volatile_data() {
    assert_eq!(
        compute_fingerprint(&["error: lost response at 2025-01-02T03:04:05.123Z pid=101 /tmp/run-1/cache in 123ms".into()]),
        compute_fingerprint(&["error: lost response at 2026-12-11T02:01:03+01:00 PID: 102 /private/var/folders/ab/cd/cache in 1.4s".into()]),
    );
    assert_ne!(
        compute_fingerprint(&["error TS2322".into()]),
        compute_fingerprint(&["error TS2323".into()])
    );
    assert_eq!(
        strip_ansi_and_progress("\x1b[32mone\x1b[0m\rfinished\r\nlast"),
        "finished\nlast"
    );
}

#[test]
fn pages_include_raw_line_boundaries() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("test.log");
    fs::write(&log, "").unwrap();
    let empty = read_log_page(&log, 0, 0).unwrap();
    assert!(empty.eof);
    assert!(empty.lines.is_empty());
    assert_eq!(empty.total_lines, 0);
    fs::write(&log, b"one\n\nlast\xff").unwrap();
    assert_eq!(read_log_page(&log, 1, 0).unwrap().next_cursor, Some(1));
    let first = read_log_page(&log, 0, 2).unwrap();
    assert_eq!(first.lines, ["one", ""]);
    assert_eq!(first.next_cursor, Some(2));
    let last = read_log_page(&log, 2, 1).unwrap();
    assert_eq!(last.lines, ["last�"]);
    assert!(last.eof);
    assert_eq!(last.total_lines, 3);
    for cursor in [3, usize::MAX] {
        let end = read_log_page(&log, cursor, 10).unwrap();
        assert!(end.eof);
        assert!(end.lines.is_empty());
    }
}

#[test]
fn runner_injects_env_and_captures_both_streams() {
    let dir = tempfile::tempdir().unwrap();
    let env = dir.path().join(".env.wt");
    fs::write(
        &env,
        "# comment\n\nexport KEY = 'private # data'\nOTHER=\"same # thing\" # comment\n",
    )
    .unwrap();
    assert_eq!(load_env_file(&env).unwrap()["OTHER"], "same # thing");
    let output = run_in_workspace(RunOptions {
        cwd: dir.path().into(),
        cmd: "printf 'begin\n'; printf 'error: %s\n' \"$KEY\" >&2; exit 7".into(),
        run_id: "run-1".into(),
    })
    .unwrap();
    assert_eq!(output.exit, 7);
    assert_eq!(output.errors, ["error: [REDACTED]"]);
    assert_eq!(
        fs::read_to_string(dir.path().join(output.log)).unwrap(),
        "begin\nerror: [REDACTED]\n"
    );
}

#[test]
fn log_writers_reject_symlinks() {
    assert_log_writers_reject_symlinks(false);
}

#[test]
fn log_writers_reject_intermediate_symlinks() {
    assert_log_writers_reject_symlinks(true);
}

fn assert_log_writers_reject_symlinks(intermediate: bool) {
    let dir = tempfile::tempdir().unwrap();
    let logs = dir.path().join(".wt/logs");
    let outside = tempfile::tempdir().unwrap();
    let target = outside.path().join("target");
    fs::write(&target, "unchanged").unwrap();
    let worker_log = logs.join("worker.log");
    if intermediate {
        fs::create_dir(logs.parent().unwrap()).unwrap();
        symlink(outside.path(), &logs).unwrap();
    } else {
        fs::create_dir_all(&logs).unwrap();
        for path in [
            &logs.join("service-test.log"),
            &worker_log,
            &logs.join("run.log"),
        ] {
            symlink(&target, path).unwrap();
        }
    }
    let service = start_service(ServiceStartOptions {
        cwd: dir.path().into(),
        name: "test".into(),
        cmd: "echo unsafe".into(),
        health: None,
        ready_timeout: Duration::ZERO,
        url: None,
    });
    let worker = spawn_detached_worker(Path::new("/bin/sh"), &[], &worker_log);
    let run = run_in_workspace(RunOptions {
        cwd: dir.path().into(),
        cmd: "echo unsafe".into(),
        run_id: "run".into(),
    });
    for err in [service.unwrap_err(), worker.unwrap_err(), run.unwrap_err()] {
        assert_eq!(err.to_structured().code, ErrorCode::PathEscape);
    }
    assert_eq!(fs::read_to_string(&target).unwrap(), "unchanged");
    assert_eq!(fs::read_dir(outside.path()).unwrap().count(), 1);
    assert_eq!(
        read_log_page(&logs.join("run.log"), 0, 1)
            .unwrap_err()
            .to_structured()
            .code,
        ErrorCode::PathEscape
    );
}

#[test]
fn runner_redacts_extra_secrets_before_persisting() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join(".env.wt"), "SECRET=env-secret\n").unwrap();
    let output = run_in_workspace_with_redactions(
        RunOptions {
            cwd: dir.path().into(),
            cmd: "printf 'error: %s extra-secret abcd xyz\n' \"$SECRET\" >&2; exit 1".into(),
            run_id: "redacted".into(),
        },
        &[
            "extra-secret".into(),
            "abcd".into(),
            "xyz".into(),
            String::new(),
        ],
    )
    .unwrap();
    let expected = "error: [REDACTED] [REDACTED] [REDACTED] [REDACTED]";
    assert_eq!(output.errors, [expected]);
    assert_eq!(
        fs::read_to_string(dir.path().join(output.log)).unwrap(),
        format!("{expected}\n")
    );
}

#[test]
fn runner_streams_multi_megabyte_output_with_short_secrets() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join(".env.wt"), "SECRET=env-secret\n").unwrap();
    let output = run_in_workspace_with_redactions(
        RunOptions {
            cwd: dir.path().into(),
            cmd: concat!(
                "printf 'error: %s xyz\n' \"$SECRET\" >&2; ",
                "dd if=/dev/zero bs=8192 count=512 2>/dev/null | tr '\\000' q; ",
                "printf 'xyz %s\n' \"$SECRET\" >&2; exit 1"
            )
            .into(),
            run_id: "large".into(),
        },
        &["xyz".into()],
    )
    .unwrap();
    assert_eq!(output.errors, ["error: [REDACTED] [REDACTED]"]);
    assert_eq!(output.cursor, Some(1));
    assert!(output.truncated);
    let log = fs::read_to_string(dir.path().join(output.log)).unwrap();
    assert_eq!(
        log,
        format!(
            "error: [REDACTED] [REDACTED]\n{}[REDACTED] [REDACTED]\n",
            "q".repeat(4 * 1024 * 1024)
        )
    );
}

#[test]
fn log_pages_bound_oversized_lines() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("test.log");
    let exact = "é".repeat(512);
    fs::write(&log, format!("{exact}\r\n{}\nlast", "é".repeat(512 * 1024))).unwrap();
    let page = read_log_page(&log, 0, 1).unwrap();
    assert_eq!(page.lines, [exact]);
    assert!(!page.truncated);
    let page = read_log_page(&log, page.next_cursor.unwrap(), 1).unwrap();
    assert!(page.truncated);
    assert_eq!(page.lines[0].chars().count(), 512);
    assert!(page.lines[0].ends_with("... [truncated]"));
    assert_eq!(page.next_cursor, Some(2));
    assert_eq!(page.total_lines, 3);
    assert!(!read_log_page(&log, 2, 1).unwrap().truncated);
}

#[test]
fn lock_contention_and_zero_timeout() {
    let dir = tempfile::tempdir().unwrap();
    let lock = ProvisionLock::wait_timeout(dir.path(), Duration::ZERO).unwrap();
    assert!(ProvisionLock::try_acquire(dir.path()).unwrap().is_none());
    assert!(ProvisionLock::wait_timeout(dir.path(), Duration::ZERO).is_err());
    drop(lock);
    assert!(ProvisionLock::try_acquire(dir.path()).unwrap().is_some());
}

#[test]
fn detached_service_and_worker() {
    const CHILD_DIR: &str = "WT_EXEC_TEST_CHILD_DIR";
    if let Some(dir) = std::env::var_os(CHILD_DIR) {
        let cwd = PathBuf::from(dir);
        let state = start_service(ServiceStartOptions {
            cwd: cwd.clone(),
            name: "fixture".into(),
            cmd: "echo ready; exec sleep 20".into(),
            health: Some("grep -q ready .wt/logs/service-fixture.log".into()),
            ready_timeout: Duration::from_secs(2),
            url: None,
        })
        .unwrap();
        fs::write(cwd.join("pgid"), state.pgid.to_string()).unwrap();
        assert!(state.healthy);
        assert_eq!(state.pid as i32, state.pgid);
        assert!(is_process_alive(state.pid));
        assert_eq!(process_pgid(state.pid), Some(state.pgid));
        assert!(!is_process_alive(0));
        assert_eq!(process_pgid(0), None);
        let mut exited = Command::new("/bin/sh")
            .args(["-c", "exit 0"])
            .spawn()
            .unwrap();
        let dead_pid = exited.id();
        assert!(exited.wait().unwrap().success());
        assert!(!is_process_alive(dead_pid));
        assert!(stop_owned_service(dead_pid, state.pgid, Duration::ZERO).is_err());
        assert!(stop_owned_service(std::process::id(), state.pgid, Duration::ZERO).is_err());
        assert!(is_process_alive(state.pid));
        stop_owned_service(state.pid, state.pgid, Duration::from_millis(300)).unwrap();
        assert_eq!(unsafe { libc::kill(-state.pgid, 0) }, -1);
        assert!(stop_process_group(1, Duration::ZERO).is_err());

        let timeout_service = start_service(ServiceStartOptions {
            cwd: cwd.clone(),
            name: "timeout".into(),
            cmd: "trap '' TERM; exec sleep 20".into(),
            health: Some("exec sleep 20".into()),
            ready_timeout: Duration::from_millis(100),
            url: None,
        })
        .unwrap();
        assert!(!timeout_service.healthy);
        stop_process_group(timeout_service.pgid, Duration::from_millis(300)).unwrap();

        let log = cwd.join("worker.log");
        let worker = spawn_detached_worker(
            std::path::Path::new("/bin/sh"),
            &[
                "-c".into(),
                "if read -r input; then exit 3; fi; echo worker; echo stderr >&2".into(),
            ],
            &log,
        )
        .unwrap();
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(1) {
            if fs::read_to_string(&log).unwrap() == "worker\nstderr\n" {
                return;
            }
            thread::sleep(Duration::from_millis(10));
        }
        stop_process_group(worker as i32, Duration::ZERO).unwrap();
        panic!("detached worker did not write both streams");
    }

    let dir = tempfile::tempdir().unwrap();
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "detached_service_and_worker"])
        .env(CHILD_DIR, dir.path())
        .stdin(Stdio::null())
        .spawn()
        .unwrap();
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(6) {
        if let Some(status) = child.try_wait().unwrap() {
            assert!(status.success());
            return;
        }
        thread::sleep(Duration::from_millis(20));
    }
    child.kill().unwrap();
    child.wait().unwrap();
    if let Ok(pgid) = fs::read_to_string(dir.path().join("pgid")) {
        let _ = stop_process_group(pgid.parse().unwrap(), Duration::ZERO);
    }
    panic!("service and worker test exceeded deadline");
}

#[test]
fn go_test_reducer_enforces_budgets_and_stable_fingerprints() {
    assert_eq!(
        detect_reducer("GOWORK=off go test -v ./..."),
        ReducerKind::GoTest
    );
    let mut pass_raw = String::new();
    for i in 0..80 {
        pass_raw.push_str(&format!(
            "=== RUN   TestCase{i}\n--- PASS: TestCase{i} (0.01s)\n"
        ));
    }
    pass_raw.push_str("PASS\nok  \tgithub.com/org/api/handlers\t0.421s\n");
    let pass = reduce_output(
        "GOWORK=off go test -v ./...",
        0,
        &pass_raw,
        421,
        PathBuf::from(".wt/logs/go-pass.log"),
    );
    assert!(pass.ok);
    let pass_json = serde_json::to_string(&pass).unwrap();
    wt_core::assert_within_token_budget("go test pass", &pass_json, wt_core::MAX_RUN_PASS_TOKENS)
        .unwrap();

    let fail_a = "\
=== RUN   TestAuth
=== RUN   TestAuth/missing_token
    auth_test.go:42: expected 401, got 200
--- FAIL: TestAuth (0.12s)
    --- FAIL: TestAuth/missing_token (0.04s)
FAIL
FAIL\tgithub.com/org/api/auth\t0.211s
";
    let fail_b = fail_a
        .replace("0.12s", "0.89s")
        .replace("0.04s", "0.31s")
        .replace("0.211s", "1.402s");
    let a = reduce_output(
        "go test ./...",
        1,
        fail_a,
        211,
        PathBuf::from(".wt/logs/go-fail-a.log"),
    );
    let b = reduce_output(
        "go test ./...",
        1,
        &fail_b,
        1402,
        PathBuf::from(".wt/logs/go-fail-b.log"),
    );
    assert!(!a.ok);
    assert_eq!(a.fingerprint, b.fingerprint);
    assert!(a.errors.iter().any(|line| line.contains("auth_test.go:42")));
    let fail_json = serde_json::to_string(&a).unwrap();
    wt_core::assert_within_token_budget("go test fail", &fail_json, wt_core::MAX_RUN_FAIL_TOKENS)
        .unwrap();

    let build_a = "# github.com/org/api\n./server.go:42:9: undefined: client\nFAIL\tgithub.com/org/api [build failed]\n";
    let build_b = "# github.com/org/api\n./handler.go:19:4: cannot use x as int\nFAIL\tgithub.com/org/api [build failed]\n";
    let ba = reduce_output(
        "go test ./...",
        1,
        build_a,
        50,
        PathBuf::from(".wt/logs/ba.log"),
    );
    let bb = reduce_output(
        "go test ./...",
        1,
        build_b,
        50,
        PathBuf::from(".wt/logs/bb.log"),
    );
    assert!(ba.errors.iter().any(|line| line.contains("server.go:42:9")));
    assert_ne!(ba.fingerprint, bb.fingerprint);
}
