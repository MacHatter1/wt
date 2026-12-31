use std::fs::{File, OpenOptions};
use std::path::Path;
use std::time::Duration;

use rusqlite::{
    Connection, OpenFlags, OptionalExtension, Transaction, TransactionBehavior, params,
};
use wt_core::{
    ErrorCode, HookInstallMeta, ProvisionStatus, ServiceOwnership, ServiceState, StructuredError,
    WorkerLease, WorkspaceRecord, WtError, WtResult,
};

use crate::sql_error;

const CURRENT_SCHEMA_VERSION: u32 = 2;
const HOOK_INSTALL_META_KEY: &str = "hook_install";

pub struct Store {
    pub(crate) connection: Connection,
}

impl Store {
    pub fn open(path: &Path) -> WtResult<Self> {
        if let Some(parent) = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            std::fs::create_dir_all(parent)?;
        }
        let mut connection = Connection::open(path).map_err(sql_error)?;
        connection
            .busy_timeout(Duration::from_secs(5))
            .map_err(sql_error)?;
        if schema_version(&connection).map_err(sql_error)? < CURRENT_SCHEMA_VERSION {
            let mode: String = connection
                .query_row("PRAGMA journal_mode = WAL", [], |row| row.get(0))
                .map_err(sql_error)?;
            if !mode.eq_ignore_ascii_case("wal") && path != Path::new(":memory:") {
                return Err(WtError::structured(StructuredError::new(
                    ErrorCode::Internal,
                    "could not enable SQLite WAL mode",
                )));
            }
            migrate(&mut connection).map_err(sql_error)?;
        }
        connection
            .pragma_update(None, "foreign_keys", true)
            .map_err(sql_error)?;
        Ok(Self { connection })
    }

    pub fn open_existing(path: &Path) -> WtResult<Option<Self>> {
        if !path.try_exists()? {
            return Ok(None);
        }
        let connection = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
            .map_err(sql_error)?;
        connection.busy_timeout(Duration::ZERO).map_err(sql_error)?;
        Ok(Some(Self { connection }))
    }

    pub(crate) fn transaction(&self) -> WtResult<Transaction<'_>> {
        Transaction::new_unchecked(&self.connection, TransactionBehavior::Immediate)
            .map_err(sql_error)
    }

    /// Replays of a request for the same repository preserve the original workspace.
    pub fn upsert_workspace(&self, workspace: &WorkspaceRecord) -> WtResult<()> {
        self.connection
            .execute(
                "INSERT INTO workspaces (id, repo_id, request_id, path, record)
             SELECT ?1, ?2, ?3, ?4, ?5
             WHERE NOT EXISTS (
                 SELECT 1 FROM workspaces WHERE repo_id = ?2 AND request_id = ?3 AND id <> ?1
             )
             ON CONFLICT (id) DO UPDATE SET repo_id = excluded.repo_id,
                 request_id = excluded.request_id, path = excluded.path, record = excluded.record",
                params![
                    workspace.id,
                    workspace.repo_id,
                    workspace.request_id,
                    workspace.path.as_os_str().as_encoded_bytes(),
                    serde_json::to_string(workspace)?
                ],
            )
            .map_err(sql_error)?;
        Ok(())
    }

    pub fn get_workspace(&self, id: &str) -> WtResult<Option<WorkspaceRecord>> {
        self.find_workspace("SELECT record FROM workspaces WHERE id = ?1", [id])
    }

    pub fn find_by_request_id(
        &self,
        repo_id: &str,
        request_id: &str,
    ) -> WtResult<Option<WorkspaceRecord>> {
        self.find_workspace(
            "SELECT record FROM workspaces WHERE repo_id = ?1 AND request_id = ?2",
            [repo_id, request_id],
        )
    }

    pub fn find_by_path(&self, path: &Path) -> WtResult<Option<WorkspaceRecord>> {
        self.find_workspace(
            "SELECT record FROM workspaces WHERE path = ?1",
            [path.as_os_str().as_encoded_bytes()],
        )
    }

    fn find_workspace(
        &self,
        query: &str,
        params: impl rusqlite::Params,
    ) -> WtResult<Option<WorkspaceRecord>> {
        let record: Option<String> = self
            .connection
            .query_row(query, params, |row| row.get(0))
            .optional()
            .map_err(sql_error)?;
        record
            .map(|record| serde_json::from_str(&record))
            .transpose()
            .map_err(Into::into)
    }

    pub fn list_workspaces(&self) -> WtResult<Vec<WorkspaceRecord>> {
        self.query_workspaces("SELECT record FROM workspaces ORDER BY id", [])
    }

    pub fn list_workspaces_for_repo(&self, repo_id: &str) -> WtResult<Vec<WorkspaceRecord>> {
        self.query_workspaces(
            "SELECT record FROM workspaces WHERE repo_id = ?1 ORDER BY id",
            [repo_id],
        )
    }

    fn query_workspaces(
        &self,
        query: &str,
        params: impl rusqlite::Params,
    ) -> WtResult<Vec<WorkspaceRecord>> {
        let mut stmt = self.connection.prepare(query).map_err(sql_error)?;
        let records = stmt
            .query_map(params, |row| row.get::<_, String>(0))
            .map_err(sql_error)?;
        records
            .map(|record| Ok(serde_json::from_str(&record.map_err(sql_error)?)?))
            .collect()
    }

    pub fn set_workspace_sparse(
        &self,
        workspace_id: &str,
        sparse: Option<&[String]>,
    ) -> WtResult<()> {
        let sparse = sparse.map(serde_json::to_string).transpose()?;
        self.connection
            .execute(
                "UPDATE workspaces SET effective_sparse_json = ?2 WHERE id = ?1",
                params![workspace_id, sparse],
            )
            .map_err(sql_error)?;
        Ok(())
    }

    pub fn get_workspace_sparse(&self, workspace_id: &str) -> WtResult<Option<Vec<String>>> {
        self.metadata(
            "SELECT effective_sparse_json FROM workspaces WHERE id = ?1",
            workspace_id,
        )?
        .map(|json| serde_json::from_str(&json))
        .transpose()
        .map_err(Into::into)
    }

    pub fn update_status(
        &self,
        id: &str,
        status: ProvisionStatus,
        updated_at: i64,
    ) -> WtResult<()> {
        let tx = self.transaction()?;
        let mut workspace = self.get_workspace(id)?.ok_or_else(|| {
            WtError::structured(StructuredError::new(
                ErrorCode::WorkspaceNotFound,
                "workspace does not exist",
            ))
        })?;
        workspace.status = status;
        workspace.updated_at = updated_at;
        tx.execute(
            "UPDATE workspaces SET record = ?2 WHERE id = ?1",
            params![id, serde_json::to_string(&workspace)?],
        )
        .map_err(sql_error)?;
        tx.commit().map_err(sql_error)
    }

    pub fn mark_owned_branch(&self, id: &str, branch: &str) -> WtResult<()> {
        self.connection
            .execute(
                "INSERT INTO workspace_metadata (workspace_id, owned_branch) VALUES (?1, ?2)
             ON CONFLICT (workspace_id) DO UPDATE SET owned_branch = excluded.owned_branch",
                params![id, branch],
            )
            .map_err(sql_error)?;
        Ok(())
    }

    pub fn owned_branch(&self, id: &str) -> WtResult<Option<String>> {
        self.metadata(
            "SELECT owned_branch FROM workspace_metadata WHERE workspace_id = ?1",
            id,
        )
    }

    pub fn provision_digest(&self, id: &str) -> WtResult<Option<String>> {
        self.metadata(
            "SELECT provision_digest FROM workspace_metadata WHERE workspace_id = ?1",
            id,
        )
    }

    fn metadata(&self, query: &str, id: &str) -> WtResult<Option<String>> {
        Ok(self
            .connection
            .query_row(query, [id], |row| row.get(0))
            .optional()
            .map_err(sql_error)?
            .flatten())
    }

    pub fn set_provision_digest(&self, id: &str, digest: &str) -> WtResult<()> {
        self.connection
            .execute(
                "INSERT INTO workspace_metadata (workspace_id, provision_digest) VALUES (?1, ?2)
             ON CONFLICT (workspace_id) DO UPDATE SET provision_digest = excluded.provision_digest",
                params![id, digest],
            )
            .map_err(sql_error)?;
        Ok(())
    }

    /// Legacy service view. Callers probe current health, and read-only opens may predate the
    /// ownership columns.
    pub fn services(&self, id: &str) -> WtResult<Vec<ServiceState>> {
        let mut stmt = self
            .connection
            .prepare(
                "SELECT name, pid, pgid, url FROM services WHERE workspace_id = ?1 ORDER BY name",
            )
            .map_err(sql_error)?;
        stmt.query_map([id], |row| {
            Ok(ServiceState {
                name: row.get(0)?,
                pid: row.get(1)?,
                pgid: row.get(2)?,
                url: row.get(3)?,
                healthy: false,
            })
        })
        .map_err(sql_error)?
        .collect::<Result<_, _>>()
        .map_err(sql_error)
    }

    pub fn put_service(&self, id: &str, service: &ServiceState) -> WtResult<()> {
        self.record_service_ownership(
            id,
            &ServiceOwnership {
                name: service.name.clone(),
                pid: service.pid,
                pgid: service.pgid,
                started_at_us: None,
                boot_id: None,
                url: service.url.clone(),
                healthy: service.healthy,
            },
        )
    }

    pub fn record_service_ownership(
        &self,
        workspace_id: &str,
        svc: &ServiceOwnership,
    ) -> WtResult<()> {
        self.connection
            .execute(
                "INSERT INTO services (workspace_id, name, pid, pgid, started_at_us, boot_id, url, healthy)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                 ON CONFLICT (workspace_id, name) DO UPDATE SET pid = excluded.pid,
                     pgid = excluded.pgid, started_at_us = excluded.started_at_us,
                     boot_id = excluded.boot_id, url = excluded.url, healthy = excluded.healthy",
                params![
                    workspace_id,
                    svc.name,
                    svc.pid,
                    svc.pgid,
                    svc.started_at_us,
                    svc.boot_id,
                    svc.url,
                    svc.healthy,
                ],
            )
            .map_err(sql_error)?;
        Ok(())
    }

    pub fn list_service_ownership(&self, workspace_id: &str) -> WtResult<Vec<ServiceOwnership>> {
        let mut stmt = self
            .connection
            .prepare(
                "SELECT name, pid, pgid, started_at_us, boot_id, url, healthy FROM services
                 WHERE workspace_id = ?1 ORDER BY name",
            )
            .map_err(sql_error)?;
        stmt.query_map([workspace_id], |row| {
            Ok(ServiceOwnership {
                name: row.get(0)?,
                pid: row.get(1)?,
                pgid: row.get(2)?,
                started_at_us: row.get(3)?,
                boot_id: row.get(4)?,
                url: row.get(5)?,
                healthy: row.get(6)?,
            })
        })
        .map_err(sql_error)?
        .collect::<Result<_, _>>()
        .map_err(sql_error)
    }

    pub fn delete_service(&self, id: &str, name: &str) -> WtResult<()> {
        self.connection
            .execute(
                "DELETE FROM services WHERE workspace_id = ?1 AND name = ?2",
                params![id, name],
            )
            .map_err(sql_error)?;
        Ok(())
    }

    pub fn set_worker_lease(&self, lease: &WorkerLease) -> WtResult<()> {
        self.connection
            .execute(
                "INSERT INTO worker_leases (workspace_id, generation, pid, pgid, started_at_us, boot_id)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT (workspace_id) DO UPDATE SET generation = excluded.generation,
                     pid = excluded.pid, pgid = excluded.pgid, started_at_us = excluded.started_at_us,
                     boot_id = excluded.boot_id",
                params![
                    lease.workspace_id,
                    lease.generation,
                    lease.pid,
                    lease.pgid,
                    lease.started_at_us,
                    lease.boot_id,
                ],
            )
            .map_err(sql_error)?;
        Ok(())
    }

    pub fn get_worker_lease(&self, workspace_id: &str) -> WtResult<Option<WorkerLease>> {
        self.connection
            .query_row(
                "SELECT workspace_id, generation, pid, pgid, started_at_us, boot_id
                 FROM worker_leases WHERE workspace_id = ?1",
                [workspace_id],
                |row| {
                    Ok(WorkerLease {
                        workspace_id: row.get(0)?,
                        generation: row.get(1)?,
                        pid: row.get(2)?,
                        pgid: row.get(3)?,
                        started_at_us: row.get(4)?,
                        boot_id: row.get(5)?,
                    })
                },
            )
            .optional()
            .map_err(sql_error)
    }

    pub fn clear_worker_lease(&self, workspace_id: &str) -> WtResult<()> {
        self.connection
            .execute(
                "DELETE FROM worker_leases WHERE workspace_id = ?1",
                [workspace_id],
            )
            .map_err(sql_error)?;
        Ok(())
    }

    pub fn set_hook_install_meta(&self, repo_id: &str, meta: &HookInstallMeta) -> WtResult<()> {
        self.connection
            .execute(
                "INSERT INTO repo_meta (repo_id, key, value) VALUES (?1, ?2, ?3)
                 ON CONFLICT (repo_id, key) DO UPDATE SET value = excluded.value",
                params![repo_id, HOOK_INSTALL_META_KEY, serde_json::to_string(meta)?],
            )
            .map_err(sql_error)?;
        Ok(())
    }

    pub fn get_hook_install_meta(&self, repo_id: &str) -> WtResult<Option<HookInstallMeta>> {
        let json: Option<String> = self
            .connection
            .query_row(
                "SELECT value FROM repo_meta WHERE repo_id = ?1 AND key = ?2",
                params![repo_id, HOOK_INSTALL_META_KEY],
                |row| row.get(0),
            )
            .optional()
            .map_err(sql_error)?;
        json.map(|json| serde_json::from_str(&json))
            .transpose()
            .map_err(Into::into)
    }

    pub fn clear_hook_install_meta(&self, repo_id: &str) -> WtResult<()> {
        self.connection
            .execute(
                "DELETE FROM repo_meta WHERE repo_id = ?1 AND key = ?2",
                params![repo_id, HOOK_INSTALL_META_KEY],
            )
            .map_err(sql_error)?;
        Ok(())
    }

    pub fn delete_workspace(&self, id: &str) -> WtResult<()> {
        self.connection
            .execute("DELETE FROM workspaces WHERE id = ?1", [id])
            .map_err(sql_error)?;
        Ok(())
    }

    /// Returns the run ID and number of prior failures with the same fingerprint.
    /// Recording the same run ID again returns the original result.
    pub fn record_run(
        &self,
        workspace_id: &str,
        run_id: &str,
        fingerprint: Option<&str>,
    ) -> WtResult<(String, u32)> {
        let tx = self.transaction()?;
        let existing = tx
            .query_row(
                "SELECT repeat_count FROM runs WHERE workspace_id = ?1 AND run_id = ?2",
                params![workspace_id, run_id],
                |row| row.get(0),
            )
            .optional()
            .map_err(sql_error)?;
        let repeat_count = match existing {
            Some(count) => count,
            None => {
                let count = match fingerprint {
                    Some(value) => self
                        .find_last_by_fingerprint(workspace_id, value)?
                        .map_or(0, |(_, count)| count.saturating_add(1)),
                    None => 0,
                };
                tx.execute(
                    "INSERT INTO runs (workspace_id, run_id, fingerprint, repeat_count)
                     VALUES (?1, ?2, ?3, ?4)",
                    params![workspace_id, run_id, fingerprint, count],
                )
                .map_err(sql_error)?;
                count
            }
        };
        tx.commit().map_err(sql_error)?;
        Ok((run_id.to_owned(), repeat_count))
    }

    pub fn find_last_by_fingerprint(
        &self,
        workspace_id: &str,
        fingerprint: &str,
    ) -> WtResult<Option<(String, u32)>> {
        self.connection
            .query_row(
                "SELECT run_id, repeat_count FROM runs WHERE workspace_id = ?1 AND fingerprint = ?2
             ORDER BY sequence DESC LIMIT 1",
                params![workspace_id, fingerprint],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(sql_error)
    }
}

fn schema_version(connection: &Connection) -> rusqlite::Result<u32> {
    connection.pragma_query_value(None, "user_version", |row| row.get(0))
}

fn migrate(connection: &mut Connection) -> rusqlite::Result<()> {
    let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    // Another opener can migrate while this connection waits for the write lock.
    if schema_version(&tx)? < CURRENT_SCHEMA_VERSION {
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS workspaces (
                 id TEXT PRIMARY KEY NOT NULL,
                 repo_id TEXT NOT NULL,
                 request_id TEXT,
                 path BLOB NOT NULL UNIQUE,
                 record TEXT NOT NULL,
                 UNIQUE (repo_id, request_id)
             );
             CREATE TABLE IF NOT EXISTS workspace_metadata (
                 workspace_id TEXT PRIMARY KEY REFERENCES workspaces(id) ON DELETE CASCADE,
                 owned_branch TEXT,
                 provision_digest TEXT
             );
             CREATE TABLE IF NOT EXISTS services (
                 workspace_id TEXT NOT NULL REFERENCES workspaces(id) ON DELETE CASCADE,
                 name TEXT NOT NULL,
                 pid INTEGER NOT NULL,
                 pgid INTEGER NOT NULL,
                 url TEXT,
                 PRIMARY KEY (workspace_id, name)
             );
             CREATE TABLE IF NOT EXISTS ports (
                 workspace_id TEXT NOT NULL REFERENCES workspaces(id) ON DELETE CASCADE,
                 name TEXT NOT NULL,
                 port INTEGER NOT NULL UNIQUE CHECK (port BETWEEN 1 AND 65535),
                 PRIMARY KEY (workspace_id, name)
             );
             CREATE TABLE IF NOT EXISTS runs (
                 sequence INTEGER PRIMARY KEY,
                 workspace_id TEXT NOT NULL REFERENCES workspaces(id) ON DELETE CASCADE,
                 run_id TEXT NOT NULL,
                 fingerprint TEXT,
                 repeat_count INTEGER NOT NULL,
                 UNIQUE (workspace_id, run_id)
             );
             CREATE INDEX IF NOT EXISTS run_fingerprints
                 ON runs (workspace_id, fingerprint, sequence DESC);
             CREATE TABLE IF NOT EXISTS trust (
                 repo_root BLOB NOT NULL,
                 hash TEXT NOT NULL,
                 scope TEXT NOT NULL,
                 PRIMARY KEY (repo_root, hash, scope)
             );
             CREATE TABLE IF NOT EXISTS recipes (
                 cache_key TEXT PRIMARY KEY NOT NULL,
                 summary TEXT NOT NULL
             );
             CREATE TABLE IF NOT EXISTS worker_leases (
                 workspace_id TEXT PRIMARY KEY,
                 generation INTEGER NOT NULL,
                 pid INTEGER NOT NULL,
                 pgid INTEGER NOT NULL,
                 started_at_us INTEGER NOT NULL,
                 boot_id TEXT NOT NULL
             );
             CREATE TABLE IF NOT EXISTS repo_meta (
                 repo_id TEXT NOT NULL,
                 key TEXT NOT NULL,
                 value TEXT NOT NULL,
                 PRIMARY KEY (repo_id, key)
             );",
        )?;
        add_column(&tx, "services", "started_at_us", "INTEGER")?;
        add_column(&tx, "services", "boot_id", "TEXT")?;
        add_column(&tx, "services", "healthy", "INTEGER NOT NULL DEFAULT 1")?;
        add_column(&tx, "workspaces", "effective_sparse_json", "TEXT")?;
        tx.pragma_update(None, "user_version", CURRENT_SCHEMA_VERSION)?;
    }
    tx.commit()
}

fn add_column(
    tx: &Transaction<'_>,
    table: &str,
    column: &str,
    definition: &str,
) -> rusqlite::Result<()> {
    let exists: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info(?1) WHERE name = ?2 COLLATE NOCASE)",
        params![table, column],
        |row| row.get(0),
    )?;
    if !exists {
        // These identifiers and definitions are migration constants.
        tx.execute_batch(&format!(
            "ALTER TABLE {table} ADD COLUMN {column} {definition}"
        ))?;
    }
    Ok(())
}

#[derive(Debug)]
pub struct RepoLock {
    _file: File,
}

impl RepoLock {
    pub fn acquire(lock_path: &Path) -> WtResult<Self> {
        let file = Self::open(lock_path)?;
        fs2::FileExt::lock_exclusive(&file)?;
        Ok(Self { _file: file })
    }

    pub fn try_acquire(lock_path: &Path) -> WtResult<Option<Self>> {
        let file = Self::open(lock_path)?;
        match fs2::FileExt::try_lock_exclusive(&file) {
            Ok(()) => Ok(Some(Self { _file: file })),
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => Ok(None),
            Err(err) => Err(err.into()),
        }
    }

    fn open(path: &Path) -> WtResult<File> {
        if let Some(parent) = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            std::fs::create_dir_all(parent)?;
        }
        Ok(OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)?)
    }
}
