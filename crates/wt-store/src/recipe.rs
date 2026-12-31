use std::path::Path;

use rusqlite::{OptionalExtension, params};
use wt_core::{RecipeSummary, WorkspaceStateFile, WtResult};

use crate::{Store, atomic_write, reject_symlink, sql_error};

pub fn get_recipe(store: &Store, cache_key: &str) -> WtResult<Option<RecipeSummary>> {
    let summary: Option<String> = store
        .connection
        .query_row(
            "SELECT summary FROM recipes WHERE cache_key = ?1",
            [cache_key],
            |row| row.get(0),
        )
        .optional()
        .map_err(sql_error)?;
    summary
        .map(|summary| serde_json::from_str(&summary))
        .transpose()
        .map_err(Into::into)
}

pub fn put_recipe(store: &Store, recipe: &RecipeSummary) -> WtResult<()> {
    store
        .connection
        .execute(
            "INSERT INTO recipes (cache_key, summary) VALUES (?1, ?2)
         ON CONFLICT (cache_key) DO UPDATE SET summary = excluded.summary",
            params![recipe.cache_key, serde_json::to_string(recipe)?],
        )
        .map_err(sql_error)?;
    Ok(())
}

pub fn write_state_file(workspace_dir: &Path, state: &WorkspaceStateFile) -> WtResult<()> {
    let state_dir = workspace_dir.join(".wt");
    reject_symlink(&state_dir)?;
    std::fs::create_dir_all(&state_dir)?;
    let mut cached = state.clone();
    cached.services.clear();
    Ok(atomic_write(
        &state_dir.join("state.json"),
        &serde_json::to_vec(&cached)?,
    )?)
}

pub fn read_state_file(workspace_dir: &Path) -> WtResult<Option<WorkspaceStateFile>> {
    reject_symlink(&workspace_dir.join(".wt"))?;
    let path = workspace_dir.join(".wt/state.json");
    reject_symlink(&path)?;
    match std::fs::read(path) {
        Ok(bytes) => {
            let mut value: serde_json::Value = serde_json::from_slice(&bytes)?;
            if let Some(fields) = value.as_object_mut() {
                fields.remove("services");
            }
            Ok(Some(serde_json::from_value(value)?))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}
