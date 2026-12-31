<div align="center">

# `wt`

**Zero-bloat, agent-first Git worktrees for macOS.**

*Instant APFS Copy-on-Write dependencies. Zero port collisions. 98%+ fewer agent tokens. Zero daemon. Zero `sudo`.*

[![macOS APFS](https://img.shields.io/badge/macOS-APFS%20CoW-000000?style=flat-square&logo=apple)](#measured-benchmarks-macos-apfs)
[![Rust](https://img.shields.io/badge/Rust-single%20binary-dea584?style=flat-square&logo=rust)](Cargo.toml)
[![Daemonless](https://img.shields.io/badge/daemon-none-2ea44f?style=flat-square)](#why-senior-engineers-can-trust-it)
[![Privileges](https://img.shields.io/badge/sudo-never-2ea44f?style=flat-square)](#why-senior-engineers-can-trust-it)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue?style=flat-square)](Cargo.toml)

</div>

---

## Why `wt` exists

`git worktree` gives you a low-level checkout. What developers (and parallel coding apps and agents like **T3 Code, Codex Desktop, Antigravity, Claude Code, and Cursor**) actually need is a **ready-to-run, isolated workspace**.

Without `wt`, every new worktree:
- Starts broken (missing `.env`, missing `node_modules`, missing build caches).
- Eats **1-2+ GB of duplicate disk** per worktree and makes Spotlight & Time Machine thrash.
- Collides on `:3000`, `:5432`, and Docker Compose container names.
- Burns **thousands of agent tokens** on setup retries, environment debugging, and noisy test logs.

`wt` is a single compiled Rust binary that turns any Git worktree, whether created by `wt open` or **automatically adopted from your existing coding apps and agents**, into a verified, isolated, token-budgeted workspace.

---

## Measured Benchmarks (macOS APFS)

Every number below is measured by [`bench/run_bench.sh`](bench/run_bench.sh) on Apple Silicon APFS (no synthetic claims):

| Metric | Raw `git worktree` + Shell | `wt` | Improvement |
| :--- | :---: | :---: | :--- |
| **Warm workspace open** (1.5 GB `node_modules`) | `1,447.7 ms` | **`321.1 ms`** | **4.5× faster** |
| **APFS physical disk delta** (1.5 GB `du -sh`) | `1.5 GB` | **`+248 KiB`** | **99.98% disk saved** |
| **Real 12k-file monorepo** (1.7 GB `frontend/node_modules`) | `12.84 s` cold | **`3.02 s`** warm | **4.25× faster** |
| **Sparse cone open** (`--sparse frontend --sparse scripts`) | `1,881.7 ms` full | **`1,114.7 ms`** | **41% faster checkout** |
| **`wt inspect --json` orientation latency** | n/a | **`3.2 - 9.8 ms`** | **< 15 ms target** |
| **Passing test output (300 lines)** | `6,442` tokens | **`25` tokens** | **99.6% fewer tokens** |
| **Failing test output (300 lines)** | `6,452` tokens | **`76` tokens** | **98.8% fewer tokens** |
| **Total tokens to first passing test (warm)** | `6,468` tokens | **`94` tokens** | **98.5% fewer tokens** |

> **Why `du -sh` lies on macOS:** `du -sh` counts apparent size and reports `1.5G` for every APFS clone even though all data extents are shared on disk. `wt`'s benchmark verifies real APFS volume delta (`+248 KiB`) alongside distinct inodes.

---

## 30-Second Quickstart

### 1. Install
```bash
cargo install --locked --git https://github.com/MacHatter1/wt
```
*(Requires Rust 1.85+ and Git 2.48+ on macOS. Installs the `wt` binary into `~/.cargo/bin/wt`.)*

### 2. Initialize once in your repository
```bash
wt init --hooks --agents
```
This:
- Generates a safe-by-default `.worktree.toml` (auto-detecting root or 1-level subdirectory lockfiles like `frontend/package-lock.json`).
- Installs a non-dirtying `post-checkout` hook wrapper (keeps tracked `.githooks/` 100% clean, preserves `pre-commit` / `pre-push` / `git-lfs` / `husky`).
- Appends a **≤ 40-token** pointer to `AGENTS.md` so AI agents know to call `wt inspect --json` and `wt run --json`.

### 3. Enable dependency CoW / `.env` cloning & approve once
Edit `.worktree.toml` to enable `strategy = "auto"` or `[files] clone = [".env*"]`, then grant explicit local trust:
```bash
wt trust --all
```

### 4. Keep using your existing tools, or drive `wt` directly
```bash
wt open --json                        # Spin up a warm, isolated worktree
wt open --sparse frontend --json      # Cone-mode sparse checkout (skips unrelated dirs)
wt inspect --json                     # Instant (<15 ms) status, ports, URLs & verify cmd
wt run --json -- npm test             # Env-injected run with 99% token-reduced output
wt run --service web                  # Detached, health-checked dev server on leased port
wt finish --land                      # Keep/publish branch and clean up workspace
wt finish --discard                   # Safely archive ref + tear down (refuses dirty/unpushed)
```

---

## Works With Your Existing Coding Apps & Agents

You don't have to abandon T3 Code, Codex Desktop, Antigravity, Claude Code, or plain `git worktree add`. Every integration converges on one idempotent primitive: **`wt adopt`**.

```mermaid
flowchart LR
    A[T3 Code / Codex Desktop / Antigravity / Claude Code / Terminal] --> B1[Layer A: Native Hooks<br/>WorktreeCreate · Setup Scripts]
    A --> B2[Layer B: Chained Git post-checkout<br/>Works even for /usr/bin/git]
    A --> B3[Layer C: Lazy Reconciliation<br/>Cleans up rm -rf & worktree remove]
    B1 --> C[wt adopt]
    B2 --> C
    B3 --> D[(SQLite Leases & Services)]
    C --> E[APFS clonefile CoW + Port Leases + .env.wt + state.json]
    E --> F[Agent calls wt inspect --json in <5 ms]
```

| Integration | How `wt` plugs in |
| :--- | :--- |
| **T3 Code / Antigravity / Terminal** | Repo-local chained Git `post-checkout` hook adopts every newly created linked worktree within a **300 ms** sync cap (slow dep installs hand off to a detached `setsid` worker so UIs never stall). |
| **Codex Desktop** | Point local-environment setup script at `wt adopt --wait` (bounded timeout, idempotent across retries). |
| **Claude Code** | `WorktreeCreate` hook calls `wt open --host claude-code` (prints **only** the absolute path to stdout; all logs to stderr/file). |
| **MCP-only harnesses** | `wt mcp` exposes an optional **4-tool stdio MCP server** (`open`, `run`, `inspect`, `finish`) with minimal schema overhead. |

---

## Engineered for Token Efficiency

Every JSON surface has a **hard, CI-enforced token budget**: any PR that bloats output fails `cargo test`:

| Surface | Hard Budget | What it returns |
| :--- | :---: | :--- |
| `AGENTS.md` pointer | **≤ 40 tokens** | One-line discovery instruction |
| `wt open --json` / `wt adopt --json` | **≤ 200 tokens** | `id`, `cwd`, `branch`, `ready`, `deps`, `urls`, `verify`, `instructions` |
| `wt inspect --json` | **≤ 250 tokens** | Fast-path `.wt/state.json` read (< 15 ms) + live service health & staleness check |
| `wt run --json` (pass) | **≤ 80 tokens** | `ok`, `exit`, `ms`, 1-line summary, raw `log` path |
| `wt run --json` (fail) | **≤ 400 tokens** | Extracted errors, normalized SHA-256 `fingerprint`, `repeat_count`, `same_as`, `cursor`, `truncated`, raw `log` path |

Built-in command-aware reducers strip ANSI codes, progress bars, and passing-test spam for **`vitest` / `jest`**, **`pytest`**, **`cargo test` / `clippy`**, **`go test`** (including `.go:` compiler errors and race detector), **`tsc`**, **`eslint`**, and package managers, while always persisting the full, secret-redacted raw log on disk with bounded-memory cursor pagination (`wt inspect --log <id> --cursor <n>`).

---

## Smart Dependency Adapters (Not Blind Copying)

Blindly copying or symlinking dependencies breaks builds. `wt` uses explicit adapters backed by an immutable cache at `~/Library/Caches/wt/deps/<key>` keyed by `sha256(lockfile + runtime ABI + CPU arch + package-manager version + install config)`:

| Ecosystem | Strategy | Why |
| :--- | :--- | :--- |
| **`pnpm` / `bun`** | Native CoW store (`--offline` first) | Already content-addressed with APFS `clonefile` |
| **`npm` / `yarn`** | Kernel `clonefile(2)` from immutable cache | Zero duplicate blocks, distinct inodes, **never symlinked** |
| **Python (`uv`)** | `uv sync --locked --link-mode=clone` | `.venv` hardcodes absolute paths; never raw-copied |
| **Rust (`cargo`)** | Native + optional `[cache] sccache = true` | `target/` fingerprints include absolute paths; never raw-cloned |
| **Go (`go.mod`)** | Native + optional `[cache] go_build = true` | `GOMODCACHE` is already shared globally across worktrees |

---

## Configuration (`.worktree.toml` & `.worktreeinclude`)

`wt` reads existing **`.worktreeinclude`** files natively and supports optional **`.worktree.toml`** for monorepos, ports, services, caches, and hooks:

```toml
[git]
fsmonitor = true
sparse = ["frontend", "scripts"]          # optional cone-mode sparse checkout

[cache]
turbo = true                             # injects TURBO_CACHE_DIR (Time-Machine excluded)
sccache = true                           # injects SCCACHE_DIR + RUSTC_WRAPPER if installed
go_build = true                          # injects GOCACHE

[files]
clone = [".env*", "frontend/.env.local"]  # APFS clonefile(2), strictly repo-contained

[deps.npm]
dir = "frontend"                          # supports polyglot/monorepo subdirectories
strategy = "auto"

[ports]
web = 3000
api = 8080

[services.web]
cmd = "npm --prefix frontend run dev"
port_env = "PORT"
preferred_port = 3000
health = "curl -sf http://127.0.0.1:$PORT/health"

[compose]
file = "docker-compose.yml"              # optional; Docker is never required

[hooks]
setup = "scripts/worktree-setup.sh"
teardown = "scripts/worktree-teardown.sh"

[commands]
verify = "npm --prefix frontend test"
```

---

## Why Senior Engineers Can Trust It

- **Never dirties tracked hooks:** If your repo commits `.githooks/` with `core.hooksPath = .githooks`, `wt init --hooks` leaves `.githooks/` untouched and installs untracked wrappers in `.git/wt/hooks/` forwarding all standard Git hooks (stdin, args, env, exit codes), while omitting unconditional `push-to-checkout` so `receive.denyCurrentBranch=updateInstead` stays intact.
- **Never breaks Git semantics:** Tracked files are always materialized by real `git` (preserving `git-lfs`, smudge/clean filters, submodules, and hooks).
- **Split-permission trust gate:** Secret copying (`--secrets`) and code/install execution (`--exec`) are approved separately by content hash, covering `.worktree.toml`, `.worktreeinclude`, workspace member manifests, and statically referenced lifecycle scripts (including `../scripts/...` and conditional `cd` chains). Untrusted repos fail non-interactively with `E_UNTRUSTED_CONFIG`.
- **Hardened filesystem & process boundaries:** Descriptor-relative `openat` + `O_NOFOLLOW` prevents symlink traversal on all runtime logs; cloned `.env` secrets are redacted in a bounded-memory stream *before* logs hit disk; service teardown uses authoritative SQLite PID/PGID ownership verified against live process groups.
- **Non-destructive by default:** `wt finish --discard` requires an explicit flag, refuses dirty or unpushed work without `--force`, preserves externally owned/adopted branches, archives to `refs/wt/archive/*`, and runs `docker compose down` **without `-v`** unless `--delete-volumes` is explicitly passed.
- **macOS hygiene built in:** `.noindex` workspace roots stop Spotlight thrashing; `setxattr(2)` (`XATTR_NOFOLLOW`) excludes disposable dependency/build caches from Time Machine in `< 0.1 ms` (never silently excluding your source code); `.DS_Store` files never block `worktree remove`.

---

## CLI Reference

| Command | Purpose |
| :--- | :--- |
| `wt open [--base <ref>] [--sparse <dir>] [--request-id <id>] [--detached] [--host claude-code] [--json]` | Create & provision an isolated workspace (idempotent via `--request-id`) |
| `wt adopt [path] [--wait] [--timeout <secs>] [--json]` | Idempotently adopt any existing Git worktree |
| `wt inspect [workspace] [--log <run_id> --cursor <n>] [--json]` | Fast-path (< 15 ms) workspace readiness, ports, URLs & log paging |
| `wt run [workspace] [--service <name>] [--json] -- <cmd...>` | Run commands or health-checked services with `.env.wt` & token-reduced output |
| `wt finish [workspace] (--land \| --discard [--force] [--delete-volumes]) [--json]` | Land branch or safely archive & tear down workspace |
| `wt init [--hooks] [--agents] [--json]` | Infer `.worktree.toml`, install non-dirtying hooks, add `AGENTS.md` pointer |
| `wt trust [--secrets] [--exec] [--all] [--json]` | Grant split-permission content-hash trust for the current repo |
| `wt gc [--apply] [--json]` | Reconcile vanished worktrees, release stale ports/services, report before reclaiming |
| `wt doctor [--agents] [--probe] [--json]` | Verify Git ≥ 2.48, APFS volume/CoW support, hooks, and active leases |
| `wt mcp` | Start the optional 4-tool stdio MCP server (`open`, `run`, `inspect`, `finish`) |

---

## Development & Benchmarks

```bash
# Run full CI checks (formatting, clippy, 72 tests, cross-target Intel macOS check)
cargo fmt --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
cargo check --workspace --all-targets --locked --target x86_64-apple-darwin

# Reproduce benchmarks locally
bench/run_bench.sh --quick    # ~5s smoke benchmark
bench/run_bench.sh            # full 1.5 GB APFS CoW + 300-line test benchmark
```

## Roadmap (v0.2)

- `snap` / `undo` checkpoints (under reserved `refs/wt/<id>/snaps/*`).
- Optional unprivileged `*.localhost` reverse proxy.
- `wt setup --global` (Git `init.templateDir` + opt-in user-level agent hooks).
