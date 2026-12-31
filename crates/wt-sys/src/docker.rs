use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use wt_core::{ComposeConfig, WtResult};

const OVERRIDE: &str = ".wt/compose.override.yml";
const COMPOSE_SOURCE: &str = ".wt/compose.source.json";

pub fn compose_project_name(repo_name: &str, ws_id: &str) -> String {
    let sanitize = |value: &str| {
        value
            .chars()
            .map(|ch| match ch {
                'a'..='z' | '0'..='9' | '-' | '_' => ch,
                'A'..='Z' => ch.to_ascii_lowercase(),
                _ => '-',
            })
            .collect::<String>()
    };
    let name = format!("{}-{}", sanitize(repo_name), sanitize(ws_id));
    let name = name.trim_matches(['-', '_']);
    if name.is_empty() {
        "wt".into()
    } else {
        name.into()
    }
}

pub fn resolve_compose_project(config: &ComposeConfig, repo_name: &str, ws_id: &str) -> String {
    config
        .project
        .clone()
        .unwrap_or_else(|| compose_project_name(repo_name, ws_id))
}

pub fn write_compose_override(
    ws_dir: &Path,
    git_common_dir: &Path,
    compose_file: &Path,
) -> WtResult<PathBuf> {
    let ws_dir = ws_dir.canonicalize()?;
    let common_dir = git_common_dir.canonicalize()?;
    let compose_file = ws_dir.join(compose_file).canonicalize()?;
    let output = Command::new("docker")
        .args(["compose", "-f"])
        .arg(&compose_file)
        .args(["config", "--services"])
        .current_dir(&ws_dir)
        .stdin(Stdio::null())
        .output()?;
    if !output.status.success() {
        return Err(io::Error::other(format!(
            "docker compose config exited with {}",
            output.status
        ))
        .into());
    }
    let common_dir = common_dir.to_str().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "Git directory must be valid UTF-8 for Compose",
        )
    })?;
    // Compose interpolates dollar signs even inside a quoted YAML value.
    let value = common_dir.replace('$', "$$");
    let services = String::from_utf8(output.stdout).map_err(io::Error::other)?;
    let services: std::collections::BTreeMap<_, _> = services.lines().filter(|name| !name.is_empty())
        .map(|name| (name, serde_json::json!({
            "volumes": [{"type": "bind", "source": value, "target": value, "read_only": true,
                "bind": {"create_host_path": false}}]
        }))).collect();
    let override_path = ws_dir.join(OVERRIDE);
    fs::create_dir_all(ws_dir.join(".wt"))?;
    fs::write(
        ws_dir.join(COMPOSE_SOURCE),
        serde_json::to_vec(&compose_file)?,
    )?;
    fs::write(
        &override_path,
        serde_json::to_vec_pretty(&serde_json::json!({ "services": services }))?,
    )?;
    Ok(override_path)
}

pub fn compose_down(ws_dir: &Path, project_name: &str, delete_volumes: bool) -> WtResult<()> {
    let ws_dir = ws_dir.canonicalize()?;
    let mut command = Command::new("docker");
    command
        .current_dir(&ws_dir)
        .stdin(Stdio::null())
        .args(["compose", "-p", project_name]);
    if ws_dir.join(OVERRIDE).is_file() {
        let compose_file: PathBuf =
            serde_json::from_slice(&fs::read(ws_dir.join(COMPOSE_SOURCE))?)?;
        command
            .arg("-f")
            .arg(compose_file)
            .arg("-f")
            .arg(ws_dir.join(OVERRIDE));
    }
    command.arg("down");
    if delete_volumes {
        command.arg("-v");
    }
    let output = command.output()?;
    if !output.status.success() {
        return Err(
            io::Error::other(format!("docker compose down exited with {}", output.status)).into(),
        );
    }
    Ok(())
}
