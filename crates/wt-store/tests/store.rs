use std::collections::BTreeMap;
use std::net::{Ipv4Addr, TcpListener};
use std::path::Path;

use rusqlite::{Connection, params};

use wt_core::{
    DepsState, ErrorCode, HookInstallMeta, ProvisionStatus, RecipeSummary, ServiceOwnership,
    ServiceState, TrustScope, WorkerLease, WorkspaceRecord, WorkspaceStateFile,
};
use wt_store::*;

fn workspace(root: &Path, id: &str) -> WorkspaceRecord {
    WorkspaceRecord {
        id: id.into(),
        repo_id: "repo".into(),
        repo_root: root.into(),
        path: root.join(id),
        branch: None,
        base_ref: "HEAD".into(),
        request_id: None,
        status: ProvisionStatus::Provisioning,
        deps: DepsState::Skipped,
        created_at: 0,
        updated_at: 0,
        pgid: None,
        compose_project: None,
    }
}

#[test]
fn migrates_v0_and_v1_without_losing_existing_rows() {
    for version in [0, 1] {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("legacy.sqlite");
        let original = workspace(dir.path(), "original");
        let connection = Connection::open(&db).unwrap();
        connection
            .execute_batch(
                "CREATE TABLE workspaces (
                     id TEXT PRIMARY KEY NOT NULL,
                     repo_id TEXT NOT NULL,
                     request_id TEXT,
                     path BLOB NOT NULL UNIQUE,
                     record TEXT NOT NULL,
                     UNIQUE (repo_id, request_id)
                 );
                 CREATE TABLE services (
                     workspace_id TEXT NOT NULL REFERENCES workspaces(id) ON DELETE CASCADE,
                     name TEXT NOT NULL,
                     pid INTEGER NOT NULL,
                     pgid INTEGER NOT NULL,
                     url TEXT,
                     PRIMARY KEY (workspace_id, name)
                 );",
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO workspaces VALUES ('original', 'repo', NULL, ?1, ?2)",
                params![
                    original.path.as_os_str().as_encoded_bytes(),
                    serde_json::to_string(&original).unwrap()
                ],
            )
            .unwrap();
        connection
            .execute_batch(
                "INSERT INTO services VALUES ('original', 'app', 42, 41, 'http://localhost:4200');",
            )
            .unwrap();
        if version == 1 {
            connection
                .execute_batch(
                    "ALTER TABLE services ADD COLUMN started_at_us INTEGER;
                     ALTER TABLE services ADD COLUMN healthy INTEGER NOT NULL DEFAULT 1;
                     UPDATE services SET started_at_us = 1234, healthy = 0;
                     ALTER TABLE workspaces ADD COLUMN effective_sparse_json TEXT;
                     UPDATE workspaces SET effective_sparse_json = '[]';
                     PRAGMA user_version = 1;",
                )
                .unwrap();
        }
        drop(connection);

        // Inspect still reads the old service projection without migrating a read-only open.
        let readonly = Store::open_existing(&db).unwrap().unwrap();
        assert_eq!(readonly.services("original").unwrap()[0].pid, 42);
        drop(readonly);

        let store = Store::open(&db).unwrap();
        assert_eq!(store.get_workspace("original").unwrap(), Some(original));
        assert_eq!(
            store.list_service_ownership("original").unwrap(),
            vec![ServiceOwnership {
                name: "app".into(),
                pid: 42,
                pgid: 41,
                started_at_us: (version == 1).then_some(1234),
                boot_id: None,
                url: Some("http://localhost:4200".into()),
                healthy: version == 0,
            }]
        );
        assert_eq!(
            store.get_workspace_sparse("original").unwrap(),
            (version == 1).then(Vec::new)
        );
        assert_eq!(store.get_worker_lease("original").unwrap(), None);
        assert_eq!(store.get_hook_install_meta("repo").unwrap(), None);
        let version: u32 = Connection::open(&db)
            .unwrap()
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap();
        assert_eq!(version, 2);
        store.delete_workspace("original").unwrap();
        assert!(store.list_service_ownership("original").unwrap().is_empty());
    }
}

#[test]
fn migrated_store_opens_while_another_connection_holds_write_lock() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("store.sqlite");
    let store = Store::open(&db).unwrap();
    let original = workspace(dir.path(), "original");
    store.upsert_workspace(&original).unwrap();
    drop(store);

    let writer = Connection::open(&db).unwrap();
    writer
        .execute_batch("BEGIN IMMEDIATE; DELETE FROM workspaces")
        .unwrap();
    let reopened = Store::open(&db).unwrap();
    assert_eq!(reopened.get_workspace("original").unwrap(), Some(original));
    writer.execute_batch("COMMIT").unwrap();
    assert_eq!(reopened.get_workspace("original").unwrap(), None);
}

#[test]
fn list_workspaces_for_repo_filters_and_orders_by_id() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(Path::new(":memory:")).unwrap();
    let last = workspace(dir.path(), "z");
    let first = workspace(dir.path(), "b");
    let mut other_repo = workspace(dir.path(), "a");
    other_repo.repo_id = "other".into();
    for record in [&last, &first, &other_repo] {
        store.upsert_workspace(record).unwrap();
    }

    assert_eq!(
        store.list_workspaces_for_repo("repo").unwrap(),
        vec![first.clone(), last.clone()]
    );
    assert_eq!(
        store.list_workspaces().unwrap(),
        vec![other_repo, first, last]
    );
    assert!(
        store
            .list_workspaces_for_repo("missing")
            .unwrap()
            .is_empty()
    );
}

#[test]
fn workspace_sparse_preserves_order_and_distinguishes_empty_from_unset() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("store.sqlite");
    let store = Store::open(&db).unwrap();
    let mut record = workspace(dir.path(), "workspace");
    store.upsert_workspace(&record).unwrap();
    assert_eq!(store.get_workspace_sparse("workspace").unwrap(), None);
    assert_eq!(store.get_workspace_sparse("missing").unwrap(), None);

    let sparse = vec![
        "services/api".into(),
        "docs/a b".into(),
        "crates/café".into(),
    ];
    store
        .set_workspace_sparse("workspace", Some(&sparse))
        .unwrap();
    record.updated_at = 1;
    store.upsert_workspace(&record).unwrap();
    let reopened = Store::open_existing(&db).unwrap().unwrap();
    assert_eq!(
        reopened.get_workspace_sparse("workspace").unwrap(),
        Some(sparse)
    );
    store.set_workspace_sparse("workspace", Some(&[])).unwrap();
    assert_eq!(
        reopened.get_workspace_sparse("workspace").unwrap(),
        Some(vec![])
    );
    store.set_workspace_sparse("workspace", None).unwrap();
    assert_eq!(reopened.get_workspace_sparse("workspace").unwrap(), None);
}

#[test]
fn service_ownership_persists_and_legacy_writes_clear_old_identity() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("store.sqlite");
    let store = Store::open(&db).unwrap();
    for id in ["one", "two"] {
        store.upsert_workspace(&workspace(dir.path(), id)).unwrap();
        assert!(store.list_service_ownership(id).unwrap().is_empty());
    }

    let mut worker = ServiceOwnership {
        name: "worker".into(),
        pid: 23,
        pgid: 21,
        started_at_us: Some(1000),
        boot_id: Some("boot".into()),
        url: Some("http://localhost:4100".into()),
        healthy: true,
    };
    let web = ServiceOwnership {
        name: "web".into(),
        healthy: false,
        ..worker.clone()
    };
    store.record_service_ownership("one", &worker).unwrap();
    store.record_service_ownership("one", &web).unwrap();
    store.record_service_ownership("two", &worker).unwrap();
    let reopened = Store::open_existing(&db).unwrap().unwrap();
    assert_eq!(
        reopened.list_service_ownership("one").unwrap(),
        vec![web.clone(), worker.clone()]
    );

    let legacy = ServiceState {
        name: worker.name.clone(),
        pid: 99,
        pgid: 98,
        url: None,
        healthy: false,
    };
    store.put_service("one", &legacy).unwrap();
    assert_eq!(
        reopened.list_service_ownership("one").unwrap()[1],
        ServiceOwnership {
            name: legacy.name,
            pid: legacy.pid,
            pgid: legacy.pgid,
            started_at_us: None,
            boot_id: None,
            url: None,
            healthy: false,
        }
    );
    assert_eq!(
        reopened.list_service_ownership("two").unwrap(),
        vec![worker.clone()]
    );
    worker.pid = 101;
    worker.healthy = false;
    store.record_service_ownership("one", &worker).unwrap();
    assert_eq!(
        reopened.list_service_ownership("one").unwrap(),
        vec![web, worker.clone()]
    );
    store.delete_service("one", "web").unwrap();
    assert_eq!(
        reopened.list_service_ownership("one").unwrap(),
        vec![worker]
    );
}

#[test]
fn worker_lease_crud() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("store.sqlite");
    let store = Store::open(&db).unwrap();
    let mut lease = WorkerLease {
        workspace_id: "one".into(),
        generation: 0,
        pid: 23,
        pgid: 21,
        started_at_us: 1000,
        boot_id: "boot-a".into(),
    };
    assert_eq!(store.get_worker_lease("one").unwrap(), None);
    store.set_worker_lease(&lease).unwrap();
    let reopened = Store::open_existing(&db).unwrap().unwrap();
    assert_eq!(
        reopened.get_worker_lease("one").unwrap(),
        Some(lease.clone())
    );

    let other = WorkerLease {
        workspace_id: "two".into(),
        ..lease.clone()
    };
    store.set_worker_lease(&other).unwrap();
    lease.generation += 1;
    lease.pid = 41;
    lease.pgid = 39;
    lease.started_at_us = 2000;
    lease.boot_id = "boot-b".into();
    store.set_worker_lease(&lease).unwrap();
    assert_eq!(reopened.get_worker_lease("one").unwrap(), Some(lease));
    store.clear_worker_lease("one").unwrap();
    store.clear_worker_lease("one").unwrap();
    assert_eq!(reopened.get_worker_lease("one").unwrap(), None);
    assert_eq!(reopened.get_worker_lease("two").unwrap(), Some(other));
}

#[test]
fn hook_install_meta_crud() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("store.sqlite");
    let store = Store::open(&db).unwrap();
    let mut meta = HookInstallMeta {
        mode: "wrapper".into(),
        prev_local_hooks_path: Some("custom hooks".into()),
        prev_effective_hooks_path: Some(".git/hooks".into()),
        backup_post_checkout: Some("post-checkout.bak".into()),
        wrapper_dir: Some("hooks".into()),
    };
    assert_eq!(store.get_hook_install_meta("repo").unwrap(), None);
    store.set_hook_install_meta("repo", &meta).unwrap();
    store.set_hook_install_meta("other-repo", &meta).unwrap();
    let reopened = Store::open_existing(&db).unwrap().unwrap();
    assert_eq!(
        reopened.get_hook_install_meta("repo").unwrap(),
        Some(meta.clone())
    );

    let original = meta.clone();
    meta.mode = "direct".into();
    meta.wrapper_dir = None;
    store.set_hook_install_meta("repo", &meta).unwrap();
    assert_eq!(reopened.get_hook_install_meta("repo").unwrap(), Some(meta));
    store.clear_hook_install_meta("repo").unwrap();
    store.clear_hook_install_meta("repo").unwrap();
    assert_eq!(reopened.get_hook_install_meta("repo").unwrap(), None);
    assert_eq!(
        reopened.get_hook_install_meta("other-repo").unwrap(),
        Some(original)
    );
}

#[test]
fn request_replay_and_workspace_crud() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("store.sqlite");
    let store = Store::open(&db).unwrap();
    let reopened = Store::open(&db).unwrap();
    assert!(store.list_workspaces().unwrap().is_empty());

    let mut original = workspace(dir.path(), "original");
    original.request_id = Some("request".into());
    store.upsert_workspace(&original).unwrap();
    let mut replay = original.clone();
    replay.id = "replay".into();
    reopened.upsert_workspace(&replay).unwrap();
    assert_eq!(
        store.find_by_request_id("repo", "request").unwrap(),
        Some(original.clone())
    );
    assert!(store.get_workspace("replay").unwrap().is_none());

    store
        .update_status("original", ProvisionStatus::Ready, 1)
        .unwrap();
    original.status = ProvisionStatus::Ready;
    original.updated_at = 1;
    assert_eq!(
        reopened.find_by_path(&original.path).unwrap(),
        Some(original.clone())
    );
    assert_eq!(reopened.list_workspaces().unwrap(), vec![original]);
    store.delete_workspace("original").unwrap();
    assert!(reopened.get_workspace("original").unwrap().is_none());
}

#[test]
fn leases_retry_bind_and_database_collisions() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("store.sqlite");
    let store = Store::open(&db).unwrap();
    let reopened = Store::open(&db).unwrap();
    for id in ["first", "second"] {
        store.upsert_workspace(&workspace(dir.path(), id)).unwrap();
    }

    let occupied = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let busy_port = occupied.local_addr().unwrap().port();
    let first = BTreeMap::from([("web".into(), busy_port)]);
    let lease = allocate_ports(&store, "first", &first).unwrap();
    let port = lease["web"];
    assert_ne!(port, busy_port);
    assert!((4100..=5999).contains(&port));
    let second =
        allocate_ports(&reopened, "second", &BTreeMap::from([("web".into(), port)])).unwrap();
    assert_ne!(second["web"], port);
    assert_eq!(allocate_ports(&reopened, "first", &first).unwrap(), lease);

    release_ports(&store, "first").unwrap();
    assert!(get_ports(&reopened, "first").unwrap().is_empty());
    let zero = BTreeMap::from([("api".into(), 0)]);
    assert!((4100..=5999).contains(&allocate_ports(&store, "first", &zero).unwrap()["api"]));
    assert!(
        allocate_ports(&store, "first", &BTreeMap::new())
            .unwrap()
            .is_empty()
    );
    assert!(get_ports(&store, "first").unwrap().is_empty());
    store.delete_workspace("second").unwrap();
    assert!(get_ports(&store, "second").unwrap().is_empty());
}

#[test]
fn trust_scopes_and_content_changes() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let store = Store::open(&root.join("store.sqlite")).unwrap();
    let config = Path::new(".worktree.toml");
    let include = Path::new(".worktreeinclude");
    std::fs::write(root.join(config), "").unwrap();
    std::fs::write(root.join(include), "").unwrap();
    let hash = compute_effective_trust_hash(root, config, Some(include), &[]).unwrap();
    assert_ne!(
        hash,
        compute_effective_trust_hash(root, config, None, &[]).unwrap()
    );
    check_trust(&store, root, &hash, &[]).unwrap();
    grant_trust(&store, root, &hash, &[TrustScope::Secrets]).unwrap();
    check_trust(&store, root, &hash, &[TrustScope::Secrets]).unwrap();
    let error = check_trust(&store, root, &hash, &[TrustScope::Exec])
        .unwrap_err()
        .to_structured();
    assert_eq!(error.code, ErrorCode::UntrustedConfig);
    assert_eq!(error.fix.as_deref(), Some("wt trust --exec"));
    grant_trust(&store, root, &hash, &[TrustScope::Exec]).unwrap();
    check_trust(
        &store,
        root,
        &hash,
        &[TrustScope::Exec, TrustScope::Secrets],
    )
    .unwrap();
    std::fs::write(root.join(config), "# changed").unwrap();
    let changed = compute_effective_trust_hash(root, config, Some(include), &[]).unwrap();
    assert!(check_trust(&store, root, &changed, &[TrustScope::Exec]).is_err());
    grant_trust(&store, root, &changed, &[TrustScope::Exec]).unwrap();
    assert!(check_trust(&store, root, &changed, &[TrustScope::Secrets]).is_err());
    assert!(check_trust(&store, root, &hash, &[TrustScope::Exec]).is_err());
}

#[test]
fn trust_recovery_hints_match_missing_scopes() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let store = Store::open(Path::new(":memory:")).unwrap();
    let secrets = TrustScope::Secrets;
    let exec = TrustScope::Exec;
    for (required, fix, keys) in [
        (
            vec![secrets, secrets],
            "wt trust --secrets",
            vec!["secrets"],
        ),
        (vec![exec], "wt trust --exec", vec!["exec"]),
        (
            vec![exec, secrets],
            "wt trust --all",
            vec!["exec", "secrets"],
        ),
    ] {
        let error = check_trust(&store, root, "hash", &required)
            .unwrap_err()
            .to_structured();
        assert_eq!(error.code, ErrorCode::UntrustedConfig);
        assert_eq!(error.fix.as_deref(), Some(fix));
        assert_eq!(error.keys, keys);
    }
    grant_trust(&store, root, "hash", &[exec]).unwrap();
    let error = check_trust(&store, root, "hash", &[exec, secrets])
        .unwrap_err()
        .to_structured();
    assert_eq!(error.fix.as_deref(), Some("wt trust --secrets"));
}

#[test]
fn untrust_revokes_one_scope_or_all_for_only_that_repo() {
    let repo = tempfile::tempdir().unwrap();
    let other = tempfile::tempdir().unwrap();
    let root = repo.path().canonicalize().unwrap();
    let repo_id = root.to_str().unwrap();
    let store = Store::open(Path::new(":memory:")).unwrap();
    let secrets = TrustScope::Secrets;
    let exec = TrustScope::Exec;
    trust::grant_scope(&store, &root, "secret-hash", secrets).unwrap();
    trust::grant_scope(&store, &root, "exec-hash", exec).unwrap();
    grant_trust(&store, other.path(), "other-hash", &[secrets, exec]).unwrap();
    assert_eq!(store.untrust(repo_id, Some(secrets)).unwrap(), 1);
    assert_eq!(store.untrust(repo_id, Some(secrets)).unwrap(), 0);
    assert!(check_trust(&store, &root, "secret-hash", &[secrets]).is_err());
    check_trust(&store, &root, "exec-hash", &[exec]).unwrap();
    trust::grant_scope(&store, &root, "secret-hash", secrets).unwrap();
    assert_eq!(store.untrust(repo_id, None).unwrap(), 2);
    assert_eq!(store.untrust(repo_id, None).unwrap(), 0);
    assert!(check_trust(&store, &root, "exec-hash", &[exec]).is_err());
    assert!(check_trust(&store, &root, "secret-hash", &[secrets]).is_err());
    check_trust(&store, other.path(), "other-hash", &[secrets, exec]).unwrap();
}

#[cfg(unix)]
#[test]
fn trust_rejects_escaping_inputs() {
    let repo = tempfile::tempdir().unwrap();
    let outside = tempfile::NamedTempFile::new().unwrap();
    let root = repo.path();
    std::fs::write(root.join("config"), "").unwrap();
    std::os::unix::fs::symlink(outside.path(), root.join("escape")).unwrap();
    let error_code = |result: wt_core::WtResult<String>| result.unwrap_err().to_structured().code;
    for invalid in [Path::new("escape"), outside.path(), Path::new("../escape")] {
        assert_eq!(
            error_code(compute_effective_trust_hash(root, invalid, None, &[])),
            ErrorCode::PathEscape
        );
        assert_eq!(
            error_code(compute_effective_trust_hash(
                root,
                Path::new("config"),
                Some(invalid),
                &[]
            )),
            ErrorCode::PathEscape
        );
        assert_eq!(
            error_code(compute_effective_trust_hash(
                root,
                Path::new("config"),
                None,
                &[invalid.into()]
            )),
            ErrorCode::PathEscape
        );
    }
}

#[test]
fn history_cache_and_atomic_files() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let store = Store::open(&root.join("store.sqlite")).unwrap();
    store.upsert_workspace(&workspace(root, "one")).unwrap();
    assert_eq!(
        store.record_run("one", "first", Some("failure")).unwrap().1,
        0
    );
    assert_eq!(store.record_run("one", "pass", None).unwrap().1, 0);
    assert_eq!(
        store
            .record_run("one", "second", Some("failure"))
            .unwrap()
            .1,
        1
    );
    assert_eq!(
        store.record_run("one", "first", Some("failure")).unwrap().1,
        0
    );
    assert_eq!(
        store.find_last_by_fingerprint("one", "failure").unwrap(),
        Some(("second".into(), 1))
    );

    let recipe = RecipeSummary::default();
    assert!(get_recipe(&store, "").unwrap().is_none());
    put_recipe(&store, &recipe).unwrap();
    assert_eq!(get_recipe(&store, "").unwrap(), Some(recipe));

    let mut state = WorkspaceStateFile {
        id: "one".into(),
        path: root.into(),
        branch: None,
        status: ProvisionStatus::Ready,
        deps: DepsState::Skipped,
        ports: BTreeMap::new(),
        urls: BTreeMap::new(),
        services: vec![],
        verify: None,
        instructions: vec![],
        last_error: None,
        updated_at: 0,
    };
    assert!(read_state_file(root).unwrap().is_none());
    write_state_file(root, &state).unwrap();
    let mut previous_file = std::fs::File::open(root.join(".wt/state.json")).unwrap();
    assert_eq!(read_state_file(root).unwrap(), Some(state.clone()));
    state.updated_at = 1;
    write_state_file(root, &state).unwrap();
    assert_eq!(read_state_file(root).unwrap(), Some(state));
    let previous: WorkspaceStateFile = serde_json::from_reader(&mut previous_file).unwrap();
    assert_eq!(previous.updated_at, 0);

    write_env_files(root, &BTreeMap::new(), None).unwrap();
    assert_eq!(std::fs::read(root.join(".env.wt")).unwrap(), b"");
    let ports = BTreeMap::from([("web-api".into(), 5999)]);
    write_env_files(root, &ports, Some("wt-one")).unwrap();
    let contents = std::fs::read_to_string(root.join(".env.wt")).unwrap();
    assert_eq!(
        contents,
        "PORT=5999\nWT_PORT_WEB_API=5999\nWT_URL_WEB_API=http://127.0.0.1:5999\nCOMPOSE_PROJECT_NAME=wt-one\n"
    );
    assert!(write_env_files(root, &ports, Some("value\nINVALID=1")).is_err());
    assert_eq!(
        std::fs::read_to_string(root.join(".env.wt")).unwrap(),
        contents
    );
}

#[test]
fn repo_lock_releases_on_drop() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("repo.lock");
    let lock = RepoLock::try_acquire(&path).unwrap().unwrap();
    assert!(RepoLock::try_acquire(&path).unwrap().is_none());
    drop(lock);
    let lock = RepoLock::try_acquire(&path).unwrap();
    assert!(lock.is_some());
}

#[test]
fn workspace_metadata_and_services_survive_reopen_and_cascade_on_delete() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("state.sqlite3");
    let store = Store::open(&db).unwrap();
    let record = workspace(dir.path(), "owned");
    store.upsert_workspace(&record).unwrap();
    assert_eq!(store.owned_branch("owned").unwrap(), None);
    assert_eq!(store.provision_digest("owned").unwrap(), None);
    store.mark_owned_branch("owned", "original-branch").unwrap();
    store.set_provision_digest("owned", "digest").unwrap();

    let first = wt_core::ServiceState {
        name: "app".into(),
        pid: 23,
        pgid: 23,
        url: Some("http://localhost:4100".into()),
        healthy: false,
    };
    store.put_service("owned", &first).unwrap();
    let restarted = wt_core::ServiceState {
        pid: 24,
        pgid: 24,
        ..first
    };
    store.put_service("owned", &restarted).unwrap();
    let reopened = Store::open_existing(&db).unwrap().unwrap();
    assert_eq!(
        reopened.owned_branch("owned").unwrap().as_deref(),
        Some("original-branch")
    );
    assert_eq!(
        reopened.provision_digest("owned").unwrap().as_deref(),
        Some("digest")
    );
    assert_eq!(reopened.services("owned").unwrap(), vec![restarted]);
    store.delete_workspace("owned").unwrap();
    store.upsert_workspace(&record).unwrap();
    assert!(reopened.services("owned").unwrap().is_empty());
    assert_eq!(reopened.owned_branch("owned").unwrap(), None);
    assert_eq!(reopened.provision_digest("owned").unwrap(), None);
}

#[test]
fn runtime_files_reject_existing_symlinks() {
    use std::{fs, os::unix::fs::symlink};
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let target = root.join("untouched");
    fs::write(&target, "untouched").unwrap();
    symlink(&target, root.join(".env.wt")).unwrap();
    assert!(write_env_files(root, &BTreeMap::new(), None).is_err());

    let workspace = WorkspaceStateFile {
        id: "id".into(),
        path: root.into(),
        branch: None,
        status: ProvisionStatus::Ready,
        deps: DepsState::Skipped,
        urls: BTreeMap::new(),
        ports: BTreeMap::new(),
        services: Vec::new(),
        verify: None,
        instructions: Vec::new(),
        last_error: None,
        updated_at: 0,
    };
    symlink(root, root.join(".wt")).unwrap();
    assert!(write_state_file(root, &workspace).is_err());
    fs::remove_file(root.join(".wt")).unwrap();
    fs::create_dir(root.join(".wt")).unwrap();
    symlink(&target, root.join(".wt/state.json")).unwrap();
    assert!(write_state_file(root, &workspace).is_err());
    assert_eq!(fs::read_to_string(&target).unwrap(), "untouched");
}
