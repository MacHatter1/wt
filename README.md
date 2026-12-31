<div align="center">

# `wt`

**Zero-bloat, agent-first Git worktrees for macOS.**

*Instant APFS Copy-on-Write dependencies. Zero port collisions. 99% fewer agent tokens. Zero daemon. Zero `sudo`.*

[![CI](https://img.shields.io/github/actions/workflow/status/MacHatter1/wt/ci.yml?branch=main&style=flat-square&logo=githubactions&logoColor=white&label=CI)](https://github.com/MacHatter1/wt/actions/workflows/ci.yml)
[![crates.io](https://img.shields.io/crates/v/wt-engine?style=flat-square&logo=rust&color=d94f1e)](https://crates.io/crates/wt-engine)
[![Release](https://img.shields.io/github/v/release/MacHatter1/wt?style=flat-square&logo=github)](https://github.com/MacHatter1/wt/releases)
[![macOS APFS](https://img.shields.io/badge/macOS-APFS%20CoW-000000?style=flat-square&logo=apple)](#measured-benchmarks-macos-apfs)
[![Daemonless](https://img.shields.io/badge/daemon-none-2ea44f?style=flat-square)](#why-senior-engineers-can-trust-it)
[![Privileges](https://img.shields.io/badge/sudo-never-2ea44f?style=flat-square)](#why-senior-engineers-can-trust-it)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue?style=flat-square)](LICENSE)

<br />

<img src="docs/assets/wt-explainer.gif" alt="wt open --json clones cached dependencies and local files into a new Git worktree with APFS copy-on-write, leases ports 3000 and 8080, and returns compact JSON. Warm open takes 415 ms. Passing test output drops from an estimated 6,442 tokens to 25." width="620" />

</div>

---

## Why `wt` exists

`git worktree` gives you a low-level checkout. What developers (and parallel coding apps and agents like **T3 Code, Codex Desktop, Antigravity, Claude Code, and Cursor**) actually need is a **ready-to-run, isolated workspace**.

Without `wt`, every new worktree:
- Starts cold (missing `.env`, missing `node_modules`, missing build caches).
- Eats **1-2+ GB of duplicate disk** per worktree and makes Spotlight & Time Machine thrash.
- Collides on `:3000`, `:8080`, and Docker Compose container names.
- Burns **thousands of agent tokens** on setup retries, environment debugging, and noisy test logs.

`wt` is a single compiled Rust binary that turns any Git worktree, whether created by `wt open` or **automatically adopted from your existing coding apps and agents**, into a verified, isolated, token-budgeted workspace.

---

## Measured Benchmarks (macOS APFS)

[`bench/run_bench.sh`](bench/run_bench.sh) measures a synthetic offline workload on APFS with generated package files, local npm and Node stand-ins, and scripted 300-line test output. One full Apple Silicon run with a 1.5 GiB fixture produced these results:

| Metric | Raw `git worktree` + Shell | `wt` | Improvement |
| :--- | :---: | :---: | :--- |
| **Open + dependency setup** (1.5 GiB fixture) | `1,435 ms` | **`415 ms` warm** | **3.5x faster** |
| **`wt inspect --json` latency** (median of 5) | n/a | **`6.07 ms`** | **< 15 ms target** |
| **Passing test output** (300 lines, est. tokens) | `6,442` tokens | **`25` tokens** | **99.6% fewer tokens** |
| **Failing test output** (300 lines, est. tokens) | `6,452` tokens | **`76` tokens** | **98.8% fewer tokens** |

> **Why `du -sh` lies on macOS:** `du -sh` counts apparent size per inode and reports `1.5G` for every APFS clone even though data extents are shared on disk. Run **`wt disk`** (`wt disk --json`) to query APFS physical extents directly via `F_LOG2PHYS_EXT` (no `sudo`) and see true physical bytes on disk, total CoW savings, and reclaimable bytes per worktree. See [`bench/README.md`](bench/README.md) for benchmark measurement details.

---

## Install & Quickstart

Requires **macOS** with **Git 2.48+** (APFS is required for copy-on-write cloning).

### 1. Install

- **Cargo (crates.io)** (requires Rust 1.88+):
  ```sh
  cargo install wt-engine
  ```
  Or directly from Git:
  ```sh
  cargo install --git https://github.com/MacHatter1/wt --locked wt-engine
  ```

- **Homebrew** (builds from the release tag):
  ```sh
  brew tap machatter1/wt https://github.com/MacHatter1/wt.git
  brew install --build-from-source machatter1/wt/wt
  ```

- **Prebuilt binaries:** Download both macOS tarballs (`aarch64-apple-darwin` for Apple Silicon, `x86_64-apple-darwin` for Intel) and `checksums.txt` from [GitHub Releases](https://github.com/MacHatter1/wt/releases). Verify with `shasum -a 256 -c checksums.txt`, extract, run `xattr -d com.apple.quarantine ./wt` if Gatekeeper blocks the verified binary (until Developer ID notarization is enabled), and move `wt` onto your `PATH`.

### 2. Initialize once in your repository

```sh
wt init --hooks --agents
git add .worktree.toml AGENTS.md
git commit -m "Configure wt"
wt trust --exec
```

`wt init` writes safe-by-default `strategy = "skip"` dependency adapters (auto-detecting root or 1-level subdirectory lockfiles), installs non-dirtying Git hook wrappers, and appends a **<= 40-token** pointer to `AGENTS.md`. To enable dependency CoW, set `strategy = "auto"` in `.worktree.toml`, commit it, and run `wt trust --exec` again. To clone local files like `.env.local`, configure `[files].clone` or `.worktreeinclude` and approve with `wt trust --secrets`.

### 3. Open, inspect, run, and finish

```sh
workspace=$(wt open) && (
  cd "$workspace" &&
  wt inspect --json &&
  wt run -- git status --short &&
  wt finish --land
)
```

`wt open` prints the workspace path. `wt finish --land` removes the worktree and keeps the branch locally so you can push and open a PR with your normal Git workflow. For a disposable workspace, use `wt finish --discard`.

---

## Works With Your Existing Coding Apps & Agents

You do not have to abandon T3 Code, Codex Desktop, Antigravity, Claude Code, or plain `git worktree add`. Every integration converges on one idempotent primitive: **`wt adopt`**.

```mermaid
flowchart LR
    A[T3 Code / Codex Desktop / Antigravity / Claude Code / Terminal] --> B1[Layer A: Native Hooks<br/>WorktreeCreate · Setup Scripts]
    A --> B2[Layer B: Chained Git post-checkout<br/>Works even for /usr/bin/git]
    A --> B3[Layer C: Lazy Reconciliation<br/>Cleans up rm -rf & worktree remove]
    B1 --> C[wt adopt]
    B2 --> C
    B3 --> D[(SQLite Leases & Services)]
    C --> E[APFS clonefile CoW + Port Leases + .env.wt + state.json]
    E --> F[Agent calls wt inspect --json in <15 ms]
```

| Integration | How `wt` plugs in |
| :--- | :--- |
| **T3 Code & other coding apps** | `wt init --hooks` installs a repo-local chained Git `post-checkout` hook that adopts new linked worktrees within a **300 ms** sync cap (slow dep installs hand off to a detached background worker while preserving existing hooks). |
| **Setup scripts (e.g. Codex Desktop)** | Run `wt adopt --wait` from the linked worktree (idempotent across retries; use `wt adopt --force` to reprovision). |
| **Claude Code** | Point a `WorktreeCreate` hook at `wt open --host claude-code` (prints **only** the absolute workspace path to stdout). |
| **MCP clients** | `wt mcp` starts a concurrent stdio MCP server exposing 6 tools (`wt_open`, `wt_inspect`, `wt_run`, `wt_finish`, `wt_list`, `wt_adopt`) plus JSON-RPC `ping`. Match responses to requests by ID. |

---

## Engineered for Token Efficiency

Every JSON surface has a **hard, CI-enforced token budget**:

| Surface | Hard Budget | What it returns |
| :--- | :---: | :--- |
| `AGENTS.md` pointer | **<= 40 tokens** | One-line discovery instruction |
| `wt open --json` / `wt adopt --json` | **<= 200 tokens** | `id`, `cwd`, `branch`, `ready`, `deps`, `urls`, `verify`, `instructions` |
| `wt inspect --json` | **<= 250 tokens** | Fast-path `.wt/state.json` read (< 15 ms) + live service health & staleness check |
| `wt run --json` (pass) | **<= 80 tokens** | `ok`, `exit`, `ms`, 1-line summary, raw `log` path |
| `wt run --json` (fail) | **<= 400 tokens** | Extracted errors, normalized SHA-256 `fingerprint`, `repeat_count`, `same_as`, `cursor`, `truncated`, raw `log` path |

Built-in command-aware reducers strip ANSI noise and passing-test spam for **`vitest` / `jest`**, **`pytest`**, **`cargo test` / `clippy`**, **`go test`** (including `.go:` compiler errors and race detector), **`tsc`**, and **`eslint`**, while persisting the full secret-redacted raw log on disk with bounded-memory cursor pagination (`wt inspect --log <run_id> --cursor <n>`).

---

## Smart Dependency Adapters (Not Blind Copying)

`wt` uses explicit adapters backed by an immutable cache keyed by `sha256(lockfile + runtime ABI + CPU arch + package-manager version + install config)`:

| Ecosystem | Strategy | Why |
| :--- | :--- | :--- |
| **`pnpm` / `bun`** | Native CoW store (`--offline` first) | Already content-addressed with APFS `clonefile` |
| **`npm` / `yarn`** | Kernel `clonefile(2)` from immutable cache | Zero duplicate blocks, distinct inodes, never symlinked |
| **Python (`uv`)** | `uv sync --locked --link-mode=clone` | `.venv` hardcodes absolute paths; never raw-copied |
| **Rust (`cargo`)** | Native + optional `[cache] sccache = true` | `target/` fingerprints include absolute paths; never raw-cloned |
| **Go (`go.mod`)** | Native + optional `[cache] go_build = true` | `GOMODCACHE` is already shared globally across worktrees |

`wt gc --apply` prunes the dependency cache using `[cache].max_bytes` (default 10 GiB) and `[cache].max_age_days` (default 14 days).

---

## Configuration (`.worktree.toml` & `.worktreeinclude`)

`wt` reads `.worktreeinclude` natively and supports `.worktree.toml` for multi-target dependencies, ports, services, caches, and hooks. Use a named `[deps.<name>]` table with `manager` and a repo-relative `dir` for monorepo subdirectories (or `[deps.npm]` shorthand for root):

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

- **Ports:** Leases are scoped per repository, probe IPv4 loopback before binding, and fall back to ports `4100-5999` when a preferred port is busy.
- **Environment:** `wt run` injects generated `.env.wt` variables (ports and URLs) while filtering execution-control keys. Your runtime loads cloned `.env` / `.env.local` files normally.

---

## Why Senior Engineers Can Trust It

- **Never dirties tracked hooks:** If your repo commits `.githooks/` with `core.hooksPath = .githooks`, `wt init --hooks` leaves `.githooks/` untouched and installs untracked wrappers under Git's common directory forwarding all standard hooks (stdin, args, env, exit codes), while omitting unconditional `push-to-checkout` so `receive.denyCurrentBranch=updateInstead` stays intact. `wt deinit` safely restores your prior hook config without overwriting later changes.
- **Split-permission trust gate:** Secret copying (`wt trust --secrets`) and code/install execution (`wt trust --exec`) are approved separately by content hash across `.worktree.toml`, `.worktreeinclude`, workspace manifests, and statically referenced lifecycle scripts. Revoke anytime with `wt untrust`.
- **Hardened filesystem & process boundaries:** Descriptor-relative `openat` + `O_NOFOLLOW` blocks symlink escapes on all runtime logs; cloned `.env*` secrets are redacted in a bounded-memory stream before logs hit disk; service teardown verifies authoritative SQLite PID/PGID, boot ID, and process start time before signaling.
- **Non-destructive by default:** `wt finish` protects edited ignored files, dirty submodules, and uncommitted changes; `--discard` checks for unpushed commits, preserves externally owned/adopted branches, archives to `refs/wt/archive/*`, scopes Docker Compose project names per workspace, and preserves volumes unless `--delete-volumes` is explicitly passed.
- **macOS hygiene built in:** `.noindex` workspace roots stop Spotlight thrashing; `setxattr(2)` (`XATTR_NOFOLLOW`) excludes disposable dependency/build caches from Time Machine; `.DS_Store` files never block `worktree remove`.

---

## CLI Reference

| Command | Purpose |
| :--- | :--- |
| `wt open [--base <ref>] [--sparse <dir>] [--request-id <id>] [--json]` | Create and provision an isolated worktree. Repeat `--sparse` for multiple directories. |
| `wt adopt [path] [--wait] [--timeout <secs>] [--force] [--json]` | Register and provision an existing Git worktree. |
| `wt list [--json]` / `wt ls` | List the repository's managed workspaces. |
| `wt disk [--json]` | Report APFS apparent vs. physical disk usage, CoW savings, and reclaimable bytes per worktree. |
| `wt inspect [workspace] [--log <run_id> --cursor <n>] [--json]` | Read workspace readiness, ports, URLs, service status, and log pages. |
| `wt run [workspace] [--json] -- <command> [args...]` | Run a command in the workspace with `.env.wt` injected and token-reduced output. |
| `wt run [workspace] --service <name>` | Start a configured, health-checked service. |
| `wt finish [workspace] --land [--branch <name>]` | Remove the worktree and keep a local branch. |
| `wt finish [workspace] --discard [--force] [--delete-volumes]` | Archive the commit under `refs/wt/archive/*` and remove the worktree. |
| `wt init [--hooks] [--agents] [--json]` | Generate `.worktree.toml`, optionally install hooks and add an `AGENTS.md` pointer. |
| `wt trust [--exec] [--secrets] [--all]` / `wt untrust` | Grant or revoke repository trust. |
| `wt deinit` | Remove the repository's `wt` hook integration. |
| `wt gc [--apply] [--json]` | Report or reclaim vanished worktrees, stale leases, and aged dependency cache. |
| `wt doctor [--agents] [--probe] [--json]` | Diagnose Git, APFS, hooks, and workspace resources. |
| `wt mcp` | Start the concurrent stdio MCP server. |

---

## Troubleshooting & Uninstall

- Run `wt doctor --probe` for an APFS and Git check, or `wt inspect --json` to inspect provisioning status and the last error.
- Run `wt gc` to preview cleanup and `wt gc --apply` to reconcile vanished worktrees and prune the dependency cache.
- Before uninstalling, finish managed worktrees, run `wt deinit` and `wt untrust` in configured repositories, and remove `.worktree.toml` / `AGENTS.md` through Git if desired.
- Uninstall the binary with `cargo uninstall wt-engine`, `brew uninstall wt`, or by removing the manual binary from your `PATH`.

---

## Development & Benchmarks

```sh
cargo fmt --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
cargo check --workspace --all-targets --locked --target x86_64-apple-darwin
cargo +1.88.0 check --workspace --all-targets --locked
bench/run_bench.sh --quick
bench/run_bench.sh
```
