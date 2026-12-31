//! Persistent workspace state, port leases, trust grants, and recipe caching.

pub mod db;
pub mod ports;
pub mod recipe;
pub mod trust;

pub use db::{RepoLock, Store};
pub use ports::{
    allocate_ports, get_ports, release_ports, write_env_files, write_env_files_with_extra,
};
pub use recipe::{get_recipe, put_recipe, read_state_file, write_state_file};
pub use trust::{check_trust, compute_effective_trust_hash, grant_trust};

fn sql_error(error: rusqlite::Error) -> wt_core::WtError {
    wt_core::WtError::structured(wt_core::StructuredError::new(
        wt_core::ErrorCode::Internal,
        format!("SQLite error: {error}"),
    ))
}

pub fn atomic_write(path: &std::path::Path, contents: &[u8]) -> std::io::Result<()> {
    use std::io::Write;

    reject_symlink(path.parent().unwrap())?;
    reject_symlink(path)?;
    let mut temp = tempfile::NamedTempFile::new_in(path.parent().unwrap())?;
    temp.write_all(contents)?;
    temp.as_file().sync_all()?;
    reject_symlink(path)?;
    temp.persist(path)?;
    Ok(())
}

pub fn reject_symlink(path: &std::path::Path) -> std::io::Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.is_symlink() => Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "symlink in workspace runtime path",
        )),
        Ok(_) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn failed_atomic_replacement_cleans_up_temporary_file() {
        let directory = tempfile::tempdir().unwrap();
        let target = directory.path().join("target");
        std::fs::create_dir(&target).unwrap();
        assert!(super::atomic_write(&target, b"").is_err());
        assert!(target.is_dir());
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 1);
    }
}
