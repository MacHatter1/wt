use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write;
use std::net::{Ipv4Addr, TcpListener};
use std::path::Path;

use rusqlite::{Connection, params};
use wt_core::{ErrorCode, StructuredError, WtError, WtResult};

use crate::{Store, atomic_write, sql_error};

const DEFAULT_PORTS: std::ops::RangeInclusive<u16> = 4100..=5999;

/// Reuses existing leases for requested names. Zero requests a default port.
/// Probes before taking the write lock and keeps new sockets bound until the claim completes.
pub fn allocate_ports(
    store: &Store,
    workspace_id: &str,
    requested: &BTreeMap<String, u16>,
) -> WtResult<BTreeMap<String, u16>> {
    loop {
        let mut previous = BTreeMap::new();
        let mut reserved = BTreeSet::new();
        {
            let mut stmt = store
                .connection
                .prepare("SELECT name, port, workspace_id = ?1 FROM ports")
                .map_err(sql_error)?;
            let rows = stmt
                .query_map([workspace_id], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get(1)?,
                        row.get::<_, bool>(2)?,
                    ))
                })
                .map_err(sql_error)?;
            for row in rows {
                let (name, port, own) = row.map_err(sql_error)?;
                if own {
                    previous.insert(name, port);
                } else {
                    reserved.insert(port);
                }
            }
        }

        let mut assigned = previous.clone();
        assigned.retain(|name, _| requested.contains_key(name));
        reserved.extend(assigned.values().copied());
        let _listeners = probe_ports(requested, &mut assigned, reserved)?;
        if claim_ports(store, workspace_id, &previous, &assigned)? {
            return Ok(assigned);
        }
    }
}

fn probe_ports(
    requested: &BTreeMap<String, u16>,
    assigned: &mut BTreeMap<String, u16>,
    mut reserved: BTreeSet<u16>,
) -> WtResult<Vec<TcpListener>> {
    let mut listeners = Vec::new();
    for (name, &port) in requested {
        if port == 0 || assigned.contains_key(name) || reserved.contains(&port) {
            continue;
        }
        if let Ok(listener) = TcpListener::bind((Ipv4Addr::LOCALHOST, port)) {
            listeners.push(listener);
            assigned.insert(name.clone(), port);
            reserved.insert(port);
        }
    }
    let mut defaults = DEFAULT_PORTS;
    for name in requested.keys() {
        if assigned.contains_key(name) {
            continue;
        }
        let (port, listener) = defaults
            .find_map(|port| {
                if reserved.contains(&port) {
                    return None;
                }
                TcpListener::bind((Ipv4Addr::LOCALHOST, port))
                    .ok()
                    .map(|listener| (port, listener))
            })
            .ok_or_else(|| {
                WtError::structured(
                    StructuredError::new(ErrorCode::PortHeld, "no bindable port in 4100..=5999")
                        .with_keys(vec![name.clone()]),
                )
            })?;
        listeners.push(listener);
        assigned.insert(name.clone(), port);
    }
    Ok(listeners)
}

fn claim_ports(
    store: &Store,
    workspace_id: &str,
    previous: &BTreeMap<String, u16>,
    assigned: &BTreeMap<String, u16>,
) -> WtResult<bool> {
    let tx = store.transaction()?;
    if leased_ports(&tx, workspace_id)? != *previous {
        return Ok(false);
    }

    tx.execute("DELETE FROM ports WHERE workspace_id = ?1", [workspace_id])
        .map_err(sql_error)?;
    for (name, port) in assigned {
        let inserted = tx
            .execute(
                "INSERT INTO ports (workspace_id, name, port) VALUES (?1, ?2, ?3)
                 ON CONFLICT (port) DO NOTHING",
                params![workspace_id, name, port],
            )
            .map_err(sql_error)?;
        if inserted == 0 {
            return Ok(false);
        }
    }
    tx.commit().map_err(sql_error)?;
    Ok(true)
}

pub fn release_ports(store: &Store, workspace_id: &str) -> WtResult<()> {
    store
        .connection
        .execute("DELETE FROM ports WHERE workspace_id = ?1", [workspace_id])
        .map_err(sql_error)?;
    Ok(())
}

pub fn get_ports(store: &Store, workspace_id: &str) -> WtResult<BTreeMap<String, u16>> {
    leased_ports(&store.connection, workspace_id)
}

fn leased_ports(connection: &Connection, workspace_id: &str) -> WtResult<BTreeMap<String, u16>> {
    let mut stmt = connection
        .prepare("SELECT name, port FROM ports WHERE workspace_id = ?1")
        .map_err(sql_error)?;
    let ports = stmt
        .query_map([workspace_id], |row| Ok((row.get(0)?, row.get(1)?)))
        .map_err(sql_error)?;
    ports.collect::<Result<_, _>>().map_err(sql_error)
}

pub fn write_env_files(
    workspace_dir: &Path,
    ports: &BTreeMap<String, u16>,
    compose_project: Option<&str>,
) -> WtResult<()> {
    write_env_files_with_extra(workspace_dir, ports, compose_project, &BTreeMap::new())
}

pub fn write_env_files_with_extra(
    workspace_dir: &Path,
    ports: &BTreeMap<String, u16>,
    compose_project: Option<&str>,
    extra: &BTreeMap<String, String>,
) -> WtResult<()> {
    let invalid =
        |message| WtError::structured(StructuredError::new(ErrorCode::InvalidArgs, message));
    let mut contents = String::new();
    if let Some((_, port)) = ports
        .get_key_value("port")
        .or_else(|| ports.first_key_value())
    {
        writeln!(contents, "PORT={port}").unwrap();
    }
    let mut keys = BTreeSet::new();
    for (name, port) in ports {
        if name.is_empty()
            || *port == 0
            || !name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
        {
            return Err(invalid("invalid port name or number for .env.wt"));
        }
        let key = name.to_ascii_uppercase().replace('-', "_");
        if !keys.insert(key.clone()) {
            return Err(invalid("duplicate port environment key"));
        }
        writeln!(
            contents,
            "WT_PORT_{key}={port}\nWT_URL_{key}=http://127.0.0.1:{port}"
        )
        .unwrap();
    }
    if let Some(project) = compose_project {
        if !project
            .as_bytes()
            .first()
            .is_some_and(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
            || !project.bytes().all(|byte| {
                byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'_' | b'-')
            })
        {
            return Err(invalid("invalid Compose project name"));
        }
        writeln!(contents, "COMPOSE_PROJECT_NAME={project}").unwrap();
    }
    for (key, value) in extra {
        if key.is_empty()
            || !key
                .bytes()
                .all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit() || byte == b'_')
            || value.contains(['\n', '\r', '\0'])
        {
            return Err(invalid("invalid extra environment entry for .env.wt"));
        }
        writeln!(contents, "{key}={value}").unwrap();
    }
    Ok(atomic_write(
        &workspace_dir.join(".env.wt"),
        contents.as_bytes(),
    )?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claim_retries_when_port_is_taken_and_rolls_back_partial_changes() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("store.sqlite");
        let store = Store::open(&db).unwrap();
        let competitor = Store::open(&db).unwrap();
        store
            .connection
            .execute_batch(
                "INSERT INTO workspaces (id, repo_id, path, record)
                 VALUES ('caller', 'repo', X'01', '{}'), ('competitor', 'repo', X'02', '{}');
             INSERT INTO ports VALUES ('caller', 'old', 6200);",
            )
            .unwrap();

        let previous = get_ports(&store, "caller").unwrap();
        let candidate = BTreeMap::from([("first".into(), 6201), ("last".into(), 6202)]);
        competitor
            .connection
            .execute("INSERT INTO ports VALUES ('competitor', 'api', 6202)", [])
            .unwrap();
        assert!(!claim_ports(&store, "caller", &previous, &candidate).unwrap());
        assert_eq!(get_ports(&store, "caller").unwrap(), previous);
        assert_eq!(
            get_ports(&store, "competitor").unwrap(),
            BTreeMap::from([("api".into(), 6202)])
        );

        let assigned = allocate_ports(&store, "caller", &candidate).unwrap();
        assert_ne!(assigned["last"], 6202);
        assert_ne!(assigned["first"], assigned["last"]);
        assert_eq!(get_ports(&competitor, "caller").unwrap(), assigned);
    }

    #[test]
    fn stale_leases_for_same_workspace_are_reloaded_before_claiming() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("store.sqlite");
        let store = Store::open(&db).unwrap();
        let competitor = Store::open(&db).unwrap();
        store.connection.execute(
            "INSERT INTO workspaces (id, repo_id, path, record) VALUES ('caller', 'repo', X'01', '{}')",
            [],
        ).unwrap();

        let previous = get_ports(&store, "caller").unwrap();
        competitor
            .connection
            .execute("INSERT INTO ports VALUES ('caller', 'api', 6201)", [])
            .unwrap();
        let candidate = BTreeMap::from([("api".into(), 6202)]);
        assert!(!claim_ports(&store, "caller", &previous, &candidate).unwrap());
        assert_eq!(
            allocate_ports(&store, "caller", &candidate).unwrap(),
            BTreeMap::from([("api".into(), 6201)])
        );
    }

    #[test]
    fn exhausted_range_preserves_previous_lease() {
        let store = Store::open(Path::new(":memory:")).unwrap();
        store
            .connection
            .execute_batch(
                "INSERT INTO workspaces (id, repo_id, request_id, path, record) VALUES ('owner', 'repo', NULL, X'01', '{}');
             INSERT INTO workspaces (id, repo_id, request_id, path, record) VALUES ('caller', 'repo', NULL, X'02', '{}');
             WITH RECURSIVE defaults(port) AS (
                 SELECT 4100 UNION ALL SELECT port + 1 FROM defaults WHERE port < 5999
             )
             INSERT INTO ports SELECT 'owner', CAST(port AS TEXT), port FROM defaults;
             INSERT INTO ports VALUES ('caller', 'old', 6000);",
            )
            .unwrap();
        let error =
            allocate_ports(&store, "caller", &BTreeMap::from([("new".into(), 0)])).unwrap_err();
        assert_eq!(error.to_structured().code, ErrorCode::PortHeld);
        assert_eq!(
            get_ports(&store, "caller").unwrap(),
            BTreeMap::from([("old".into(), 6000)])
        );
    }
}
