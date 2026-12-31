mod admin;
mod mcp;
mod trust_inputs;
mod workspace;

use std::{
    path::{Path, PathBuf},
    process::{Command, ExitCode, Stdio},
    time::Duration,
};

use clap::{Args, Parser, Subcommand, ValueEnum};
use serde::Deserialize;
use serde_json::{Value, json};
use wt_core::{ErrorCode, StructuredError, WtError, WtResult};

#[derive(Parser)]
/// Manage Git worktree workspaces.
#[command(name = "wt", version = concat!(env!("CARGO_PKG_VERSION"), " (MacHatter1/wt)"))]
struct Cli {
    #[command(subcommand)]
    command: Action,
}

#[derive(Subcommand)]
enum Action {
    /// Create or recover a workspace.
    Open(Open),
    /// Provision an existing worktree.
    Adopt(Adopt),
    #[command(name = "_provision", hide = true)]
    Provision { path: PathBuf },
    #[command(name = "_hook-adopt", hide = true)]
    HookAdopt { path: PathBuf },
    /// Run a command or start a workspace service.
    Run(Run),
    /// Show workspace state or read a page of its logs.
    Inspect(Inspect),
    /// Land or discard a workspace.
    Finish(Finish),
    /// Initialize workspace configuration and integrations.
    Init {
        #[arg(long)]
        hooks: bool,
        #[arg(long)]
        agents: bool,
        #[arg(long)]
        json: bool,
    },
    /// Grant trust to the current checkout’s workspace configuration.
    Trust {
        #[arg(long)]
        secrets: bool,
        #[arg(long)]
        exec: bool,
        #[arg(long)]
        all: bool,
        #[arg(long)]
        json: bool,
    },
    /// List Git worktrees and their workspace state.
    #[command(alias = "ls")]
    List {
        #[arg(long)]
        json: bool,
    },
    /// Revoke workspace configuration trust for the current checkout.
    Untrust {
        #[arg(long)]
        secrets: bool,
        #[arg(long)]
        exec: bool,
        #[arg(long)]
        all: bool,
        #[arg(long)]
        json: bool,
    },
    /// Remove installed Git hooks and agent instructions.
    Deinit {
        #[arg(long)]
        hooks: bool,
        #[arg(long)]
        agents: bool,
        #[arg(long)]
        all: bool,
        #[arg(long)]
        json: bool,
    },
    /// Find or reclaim stale worktrees and dependency caches.
    Gc {
        #[arg(long)]
        apply: bool,
        #[arg(long)]
        json: bool,
    },
    /// Show the disk space each worktree really uses and what removing it would free.
    Disk {
        #[arg(long)]
        json: bool,
    },
    /// Check Git, filesystem, and workspace integration settings.
    Doctor {
        #[arg(long)]
        agents: bool,
        #[arg(long)]
        probe: bool,
        #[arg(long)]
        json: bool,
    },
    /// Serve workspace tools over MCP stdio.
    Mcp,
}

#[derive(Clone, ValueEnum)]
enum Host {
    ClaudeCode,
}

#[derive(Args, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Open {
    #[arg(long)]
    base: Option<String>,
    #[arg(long)]
    slug: Option<String>,
    #[arg(long)]
    request_id: Option<String>,
    #[arg(long)]
    detached: bool,
    #[arg(long)]
    sparse: Vec<String>,
    #[arg(long)]
    #[serde(skip)]
    host: Option<Host>,
    #[arg(long)]
    #[serde(skip)]
    json: bool,
}

#[derive(Args, Deserialize)]
#[serde(deny_unknown_fields)]
struct Adopt {
    path: Option<PathBuf>,
    #[arg(long)]
    #[serde(default)]
    wait: bool,
    #[arg(long, default_value_t = 120)]
    #[serde(default = "default_timeout")]
    timeout: u64,
    #[arg(long)]
    #[serde(default)]
    force: bool,
    #[arg(long, hide = true)]
    #[serde(skip)]
    from_hook: bool,
    #[arg(long)]
    #[serde(skip)]
    json: bool,
}

impl Adopt {
    fn execute(&self) -> WtResult<Value> {
        workspace::adopt(
            self.path.as_deref(),
            self.wait.then(|| Duration::from_secs(self.timeout)),
            self.force,
            false,
        )
        .and_then(workspace::open_json)
    }
}

#[derive(Args, Deserialize)]
#[serde(deny_unknown_fields)]
struct Run {
    workspace: Option<PathBuf>,
    #[arg(long)]
    service: Option<String>,
    #[arg(long, default_value_t = 120)]
    #[serde(default = "default_timeout")]
    wait_timeout: u64,
    #[arg(long)]
    #[serde(skip)]
    json: bool,
    #[arg(last = true)]
    #[serde(default)]
    cmd: Vec<String>,
}

fn default_timeout() -> u64 {
    120
}

#[derive(Args, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Inspect {
    workspace: Option<PathBuf>,
    #[arg(long)]
    log: Option<String>,
    #[arg(long, default_value_t)]
    cursor: usize,
    #[arg(long)]
    #[serde(skip)]
    json: bool,
}

#[derive(Args, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Finish {
    workspace: Option<PathBuf>,
    #[arg(long)]
    land: bool,
    #[arg(long)]
    branch: Option<String>,
    #[arg(long)]
    discard: bool,
    #[arg(long)]
    force: bool,
    #[arg(long)]
    delete_volumes: bool,
    #[arg(long)]
    #[serde(skip)]
    json: bool,
}

fn error(code: ErrorCode, message: impl Into<String>) -> WtError {
    WtError::structured(StructuredError::new(code, message))
}

fn git_command(path: &Path) -> Command {
    let mut git = Command::new("git");
    git.current_dir(path).stdin(Stdio::null());
    for key in [
        "GIT_DIR",
        "GIT_INDEX_FILE",
        "GIT_WORK_TREE",
        "GIT_COMMON_DIR",
    ] {
        git.env_remove(key);
    }
    git
}

fn git(path: &Path, args: &[&str]) -> WtResult<String> {
    let result = git_command(path).args(args).output()?;
    if !result.status.success() {
        return Err(error(
            ErrorCode::GitFailed,
            String::from_utf8_lossy(&result.stderr).trim(),
        ));
    }
    Ok(String::from_utf8_lossy(&result.stdout)
        .trim_end_matches('\n')
        .to_owned())
}

fn path_or_cwd(path: Option<&Path>) -> WtResult<PathBuf> {
    Ok(match path {
        Some(path) => path.canonicalize()?,
        None => std::env::current_dir()?.canonicalize()?,
    })
}

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn component(value: &str) -> bool {
    !value.is_empty()
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

fn bounded_json(value: Value, max: usize, fallback: Value) -> Value {
    if wt_core::estimate_tokens(&value.to_string()) <= max {
        value
    } else {
        fallback
    }
}

fn output_limit() -> Value {
    json!({"code": "E_INTERNAL", "msg": "Output exceeded token budget"})
}

fn bounded_error(err: wt_core::StructuredError, max: usize) -> Value {
    let code = err.code;
    bounded_json(
        json!({"error": err}),
        max,
        json!({"error": {"code": code, "msg": "Diagnostic exceeded token budget"}}),
    )
}

fn execute(action: Action) -> (WtResult<Value>, bool, i32) {
    let (result, json) = match action {
        Action::Open(args) => {
            let result = workspace::open(&args);
            if args.host.is_some() {
                return (
                    result.map(|output| Value::String(output.cwd.display().to_string())),
                    false,
                    0,
                );
            }
            let result = result.and_then(|output| {
                if args.json {
                    Ok(workspace::open_json(output)?)
                } else {
                    Ok(json!(output.cwd))
                }
            });
            (result, args.json)
        }
        Action::Adopt(args) => {
            if args.from_hook {
                let _ = workspace::hook_adopt(args.path.as_deref());
                return (Ok(Value::Null), false, 0);
            }
            (args.execute(), args.json)
        }
        Action::Provision { path } => (workspace::provision(&path).map(|()| Value::Null), false),
        Action::HookAdopt { path } => (
            workspace::hook_adopt_worker(&path).map(|()| Value::Null),
            false,
        ),
        Action::Run(args) => {
            let result = workspace::run(&args);
            let exit = result
                .as_ref()
                .ok()
                .and_then(|value| value["exit"].as_i64())
                .unwrap_or_default() as i32;
            return (result, args.json, exit);
        }
        Action::Inspect(args) => (workspace::inspect(&args), args.json),
        Action::Finish(args) => (admin::finish(&args), args.json),
        Action::Init {
            hooks,
            agents,
            json,
        } => (admin::init(hooks, agents), json),
        Action::Trust {
            secrets,
            exec,
            all,
            json,
        } => (admin::trust(secrets || all, exec || all), json),
        Action::List { json } => (
            admin::list().map(|value| {
                if json {
                    value
                } else {
                    admin::list_human(&value)
                }
            }),
            json,
        ),
        Action::Untrust {
            secrets,
            exec,
            all,
            json,
        } => (admin::untrust(secrets, exec, all), json),
        Action::Deinit {
            hooks,
            agents,
            all,
            json,
        } => {
            let all = all || !(hooks || agents);
            (admin::deinit(hooks || all, agents || all), json)
        }
        Action::Gc { apply, json } => (admin::gc(apply), json),
        Action::Disk { json } => (
            admin::disk().map(|report| {
                if json {
                    admin::disk_json(&report)
                } else {
                    admin::disk_human(&report)
                }
            }),
            json,
        ),
        Action::Doctor {
            agents,
            probe,
            json,
        } => (admin::doctor(agents, probe), json),
        Action::Mcp => (mcp::serve().map(|()| Value::Null), false),
    };
    (result, json, 0)
}

fn main() -> ExitCode {
    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        Err(err) if !err.use_stderr() => {
            let _ = err.print();
            return ExitCode::SUCCESS;
        }
        Err(err) => {
            eprintln!("E_INVALID_ARGS: {err}");
            return ExitCode::from(2);
        }
    };
    let max_error_tokens = match &cli.command {
        Action::Open(_) | Action::Adopt(_) => wt_core::MAX_OPEN_TOKENS,
        Action::Inspect(_) => wt_core::MAX_INSPECT_TOKENS,
        Action::Run(_) => wt_core::MAX_RUN_FAIL_TOKENS,
        _ => usize::MAX,
    };
    let (result, json, exit) = execute(cli.command);
    match result {
        Ok(Value::Null) => {}
        Ok(Value::String(value)) if !json => println!("{value}"),
        Ok(value) if json => println!("{value}"),
        Ok(value) => println!("{value:#}"),
        Err(err) => {
            if json {
                println!("{}", bounded_error(err.to_structured(), max_error_tokens));
            } else {
                eprintln!("{err}");
            }
            return ExitCode::FAILURE;
        }
    }
    ExitCode::from(u8::try_from(exit).unwrap_or(1))
}
