# wt

`wt` provisions isolated Git worktrees on macOS. It can reuse dependencies with
APFS copy-on-write, clone selected local files, lease ports, and reduce command
output to compact JSON with a log path for details. It ships as a single Rust
binary and runs without a daemon or `sudo`.

<p align="center">
  <img src="docs/assets/wt-explainer.gif" alt="wt open --json clones cached dependencies and local files into a new Git worktree with APFS copy-on-write, leases ports 3000 and 8080, and returns compact JSON. Warm open takes 415 ms. Passing test output drops from an estimated 6,442 tokens to 25." width="620" />
</p>

## Install

Use macOS with Git 2.48 or later. APFS is required for copy-on-write cloning.

- **Prebuilt binaries.** Download both macOS tarballs and `checksums.txt` from
  [GitHub Releases](https://github.com/MacHatter1/wt/releases). Verify the downloads
  in the same directory with `shasum -a 256 -c checksums.txt`, then extract the
  `aarch64-apple-darwin` archive for Apple Silicon or `x86_64-apple-darwin` for
  Intel. If macOS Gatekeeper blocks the verified binary, run
  `xattr -d com.apple.quarantine ./wt` in the extraction directory until
  Developer ID notarization is enabled. Move `wt` to a directory on your `PATH`.
- **Homebrew.** [The formula](Formula/wt.rb) builds from the v0.2.0 source tag.

  ```sh
  brew tap machatter1/wt https://github.com/MacHatter1/wt.git
  brew install --build-from-source machatter1/wt/wt
  ```

  From a checkout, Homebrew versions that accept formula paths can use
  `brew install --build-from-source ./Formula/wt.rb`.

- **Cargo (crates.io).** Install the `wt` binary with Rust 1.88 or later.

  ```sh
  cargo install wt-engine
  ```

  Or install directly from Git:

  ```sh
  cargo install --git https://github.com/MacHatter1/wt --locked wt-engine
  ```

## Quickstart

Initialize `wt` from the main checkout of an existing Git repository.

```sh
wt init --hooks --agents
git add .worktree.toml AGENTS.md
git commit -m "Configure wt"
wt trust --exec
```

`wt init` writes `strategy = "skip"` for the default dependency adapters. To
enable provisioning, set the relevant adapter to `strategy = "auto"` in
`.worktree.toml`, commit the change, and run `wt trust --exec` again. Commit
`.worktree.toml` and `AGENTS.md` so linked worktrees inherit the configuration and
instructions. To clone local files, configure `[files].clone` or
`.worktreeinclude` and approve with `wt trust --secrets`.

```sh
workspace=$(wt open) && (
  cd "$workspace" &&
  wt inspect --json &&
  wt run -- git status --short &&
  wt finish --land
)
```

`wt open` prints the workspace path. `wt finish --land` removes the worktree and
keeps the branch locally. Use your normal Git workflow to push and open a pull
request. For a disposable workspace, use `wt finish --discard` on the last line.

## Coding app and agent integrations

- **T3 Code and other coding apps that create Git worktrees.** Install the
  repo-local hook with `wt init --hooks`. The chained Git `post-checkout` hook
  adopts new linked worktrees and hands slower provisioning to a background
  worker while preserving existing hooks.
- **Setup scripts.** Run `wt adopt --wait` from the linked worktree or pass its
  path. Repeating adoption normally reuses a ready workspace. Use
  `wt adopt --force` to reprovision it.
- **Claude Code.** A `WorktreeCreate` hook can call `wt open --host claude-code`,
  which prints the absolute workspace path to stdout.
- **MCP clients.** Start the stdio server with `wt mcp` from the repository.
  The v0.2.0 server exposes `wt_open`, `wt_inspect`, `wt_run`, `wt_finish`,
  `wt_list`, and `wt_adopt`. It answers the JSON-RPC `ping` method and
  dispatches requests concurrently. Match responses to requests by ID.

## Configuration

`wt` reads `.worktree.toml` for dependencies, ports, services, caches, and hooks.
Use a named `[deps.<name>]` table for each target, with `manager` and a
repo-relative `dir` for each named directory. The `[deps.npm]` shorthand uses
the table name as the manager. The `frontend` and `admin` targets each have
their own npm install.

```toml
[git]
fsmonitor = true
sparse = ["frontend", "admin", "scripts"]

[cache]
turbo = true
sccache = true
go_build = true
max_bytes = 10737418240
max_age_days = 14

[files]
clone = [".env.local", "frontend/.env.local"]

[deps.frontend]
manager = "npm"
dir = "frontend"
strategy = "auto"

[deps.admin]
manager = "npm"
dir = "admin"
strategy = "auto"

[ports]
web = 3000
api = 8080

[services.web]
cmd = "npm --prefix frontend run dev"
port_env = "PORT"
preferred_port = 3000
health = "curl -sf http://127.0.0.1:$PORT/health"

[commands]
verify = "npm --prefix frontend test"
```

- **Dependencies.** The npm and Yarn adapters can clone `node_modules` from the
  dependency cache on APFS. pnpm and Bun use their native stores, and uv
  provisions a virtual environment in the worktree. Cargo and Go can use
  native caches and the optional build cache settings above.
- **Cache limits.** `wt gc --apply` prunes the dependency cache using
  `[cache].max_bytes` (default 10 GiB) and `[cache].max_age_days` (default 14
  days).
- **Ports.** Leases are scoped to one repository. New allocations probe by
  binding to IPv4 loopback and fall back to ports 4100 through 5999 when a
  preferred port is unavailable. Other repositories or programs can claim a
  port between probing and service startup.
- **Environment.** `wt run` automatically injects the generated `.env.wt`
  variables, including port and URL values. Your application or runtime loads
  cloned `.env` and `.env.local` files as it normally would.
- **Trust.** `wt trust --exec` approves dependency installation and configured
  code execution. `wt trust --secrets` approves cloning local files.
  Approvals are tied to hashes of the relevant inputs. Review and approve
  changed inputs before using them.

## CLI reference

| Command | Purpose |
| :--- | :--- |
| `wt open [--base <ref>] [--sparse <dir>] [--request-id <id>] [--json]` | Create and provision a worktree. Repeat `--sparse` for multiple directories. |
| `wt adopt [path] [--wait] [--timeout <secs>] [--force] [--json]` | Register and provision an existing Git worktree. |
| `wt list [--json]` / `wt ls` | List the repository's managed workspaces. |
| `wt inspect [workspace] [--log <run_id> --cursor <n>] [--json]` | Read workspace readiness, ports, URLs, service status, and log pages. |
| `wt run [workspace] [--json] -- <command> [args...]` | Run a command in the workspace with the environment from `.env.wt`. |
| `wt run [workspace] --service <name>` | Start a configured service. |
| `wt finish [workspace] --land [--branch <name>]` | Remove the worktree and keep a local branch. Specify a branch when landing a detached workspace. |
| `wt finish [workspace] --discard [--force] [--delete-volumes]` | Archive the commit and remove the worktree. |
| `wt init [--hooks] [--agents] [--json]` | Generate configuration, optionally install hooks and add an `AGENTS.md` pointer. |
| `wt trust [--exec] [--secrets] [--all]` / `wt untrust` | Grant or revoke repository trust. |
| `wt deinit` | Remove the repository's wt hook integration. |
| `wt gc [--apply] [--json]` | Report stale workspace state and cache cleanup. Apply cleanup when requested. |
| `wt doctor [--agents] [--probe] [--json]` | Diagnose Git, APFS, hooks, and workspace resources. |
| `wt mcp` | Start the stdio MCP server. |

`wt finish` protects edited ignored files and dirty submodules as well as
ordinary uncommitted changes. Use `--discard --force` only when you intend to
remove that local work. Discard also checks for unpushed commits and archives the
workspace commit under `refs/wt/archive/*`. Archived commits preserve committed
files. Compose volumes are removed only with `--delete-volumes`.

## Troubleshooting and uninstall

- Run `wt doctor --probe` for an APFS and Git setup check. Use
  `wt inspect --json` to see the workspace's provisioning status and last error.
- Use `wt gc` to preview cleanup. Run `wt gc --apply` to reconcile vanished
  worktrees, release their resources, and prune the dependency cache.
- Before uninstalling the binary, finish any managed worktrees you no longer
  need. In each configured repository, run `wt deinit` to undo hook setup and
  `wt untrust` to revoke local approvals. Review `.worktree.toml` and the
  `AGENTS.md` instructions before removing them through Git.
- Remove the binary with `brew uninstall wt` or `cargo uninstall wt-engine` for
  those installation methods. For a manually installed binary, remove the
  `wt` executable from your `PATH`.

## Benchmarks and development

[`bench/run_bench.sh`](bench/run_bench.sh) measures a synthetic offline
workload on APFS with generated package files, local npm and Node stand-ins,
and scripted test output. One full Apple Silicon run with a 1.5 GiB fixture
and 300 test lines produced these results.

| Metric | Raw Git and shell | `wt` |
| :--- | ---: | ---: |
| Open plus dependency setup | 1,435 ms | 415 ms warm |
| Workspace inspection, median of 5 | | 6.07 ms |
| Passing output, estimated tokens | 6,442 | 25 |
| Failing output, estimated tokens | 6,452 | 76 |

Token estimates use stdout and stderr. The harness also reports the change
in filesystem allocation, which includes other writes to the volume. The
inspect smoke test requires a median below 15 ms. See the
[benchmark notes](bench/README.md) for measurement details.

```sh
cargo fmt --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
cargo check --workspace --all-targets --locked --target x86_64-apple-darwin
cargo +1.88.0 check --workspace --all-targets --locked
bench/run_bench.sh --quick
bench/run_bench.sh
```
