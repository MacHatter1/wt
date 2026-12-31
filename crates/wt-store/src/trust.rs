use std::path::{Path, PathBuf};

use rusqlite::params;
use sha2::{Digest, Sha256};
use wt_core::config::ensure_contained_in_repo;
use wt_core::{ErrorCode, StructuredError, TrustScope, WtError, WtResult};

use crate::{Store, sql_error};

pub fn compute_effective_trust_hash(
    repo_root: &Path,
    config_path: &Path,
    include_path: Option<&Path>,
    hook_scripts: &[PathBuf],
) -> WtResult<String> {
    fn field(hasher: &mut Sha256, bytes: &[u8]) {
        hasher.update((bytes.len() as u64).to_le_bytes());
        hasher.update(bytes);
    }

    let root = repo_root.canonicalize()?;
    let mut hasher = Sha256::new();
    field(&mut hasher, b"wt-trust-v1");
    field(&mut hasher, root.as_os_str().as_encoded_bytes());
    let mut hash_file = |role: &[u8], path: &Path| -> WtResult<()> {
        let resolved = ensure_contained_in_repo(&root, path)?;
        field(&mut hasher, role);
        field(&mut hasher, path.as_os_str().as_encoded_bytes());
        field(&mut hasher, &std::fs::read(resolved)?);
        Ok(())
    };
    hash_file(b"config", config_path)?;
    if let Some(path) = include_path {
        hash_file(b"include", path)?;
    }
    for path in hook_scripts {
        hash_file(b"hook", path)?;
    }
    Ok(format!("{:x}", hasher.finalize()))
}

/// Hash logical input names and bytes independent of checkout location.
pub fn hash_trust_inputs(inputs: &[(PathBuf, Option<Vec<u8>>)]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"wt-effective-inputs-v2");
    for (name, contents) in inputs {
        let name = name.as_os_str().as_encoded_bytes();
        hasher.update((name.len() as u64).to_le_bytes());
        hasher.update(name);
        if let Some(contents) = contents {
            hasher.update([1]);
            hasher.update((contents.len() as u64).to_le_bytes());
            hasher.update(contents);
        } else {
            hasher.update([0]);
        }
    }
    format!("{:x}", hasher.finalize())
}

/// Replace a grant for one scope independently of other scopes.
pub fn grant_scope(store: &Store, root: &Path, hash: &str, scope: TrustScope) -> WtResult<()> {
    let root = root.canonicalize()?;
    let tx = store.transaction()?;
    tx.execute(
        "DELETE FROM trust WHERE repo_root = ?1 AND scope = ?2",
        params![root.as_os_str().as_encoded_bytes(), scope_name(scope)],
    )
    .map_err(sql_error)?;
    tx.execute(
        "INSERT INTO trust (repo_root, hash, scope) VALUES (?1, ?2, ?3)",
        params![root.as_os_str().as_encoded_bytes(), hash, scope_name(scope)],
    )
    .map_err(sql_error)?;
    tx.commit().map_err(sql_error)
}

pub fn grant_trust(
    store: &Store,
    repo_root: &Path,
    hash: &str,
    scopes: &[TrustScope],
) -> WtResult<()> {
    if scopes.is_empty() {
        return Ok(());
    }
    let root = repo_root.canonicalize()?;
    let root = root.as_os_str().as_encoded_bytes();
    let tx = store.transaction()?;
    tx.execute(
        "DELETE FROM trust WHERE repo_root = ?1 AND hash <> ?2",
        params![root, hash],
    )
    .map_err(sql_error)?;
    for &scope in scopes {
        tx.execute(
            "INSERT INTO trust (repo_root, hash, scope) VALUES (?1, ?2, ?3)
                    ON CONFLICT DO NOTHING",
            params![root, hash, scope_name(scope)],
        )
        .map_err(sql_error)?;
    }
    tx.commit().map_err(sql_error)
}

pub fn check_trust(
    store: &Store,
    repo_root: &Path,
    hash: &str,
    required: &[TrustScope],
) -> WtResult<()> {
    if required.is_empty() {
        return Ok(());
    }
    let root = repo_root.canonicalize()?;
    let root = root.as_os_str().as_encoded_bytes();
    let mut stmt = store
        .connection
        .prepare("SELECT scope FROM trust WHERE repo_root = ?1 AND hash = ?2")
        .map_err(sql_error)?;
    let granted = stmt
        .query_map(params![root, hash], |row| row.get::<_, String>(0))
        .map_err(sql_error)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(sql_error)?;
    let mut missing = Vec::new();
    for &scope in required {
        let name = scope_name(scope);
        if !missing.contains(&name) && !granted.iter().any(|granted| granted == name) {
            missing.push(name);
        }
    }
    let fix = match missing.as_slice() {
        [] => return Ok(()),
        ["secrets"] => "wt trust --secrets",
        ["exec"] => "wt trust --exec",
        _ => "wt trust --all",
    };
    Err(WtError::structured(
        StructuredError::new(
            ErrorCode::UntrustedConfig,
            "effective repository configuration requires trust",
        )
        .with_fix(fix)
        .with_keys(missing.into_iter().map(str::to_owned).collect()),
    ))
}

fn scope_name(scope: TrustScope) -> &'static str {
    match scope {
        TrustScope::Secrets => "secrets",
        TrustScope::Exec => "exec",
    }
}

impl Store {
    /// Revoke grants for the given canonical repository path (the trust ledger's repository key).
    pub fn untrust(&self, repo_id: &str, scope: Option<TrustScope>) -> WtResult<usize> {
        let root = Path::new(repo_id).as_os_str().as_encoded_bytes();
        self.connection
            .execute(
                "DELETE FROM trust WHERE repo_root = ?1 AND (?2 IS NULL OR scope = ?2)",
                params![root, scope.map(scope_name)],
            )
            .map_err(sql_error)
    }
}
